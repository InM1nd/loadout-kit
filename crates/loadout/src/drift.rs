//! Desired (resolved manifest) vs live state. A single list of `Change`s
//! drives both `check` drift reporting and the `plan` action list.

use std::collections::BTreeMap;
use std::path::PathBuf;

use claude_core::live::LiveConfig;
use serde::Serialize;
use serde_json::Value;

use crate::manifest::{Layer, McpEntry, McpSpec, Resolved};
use crate::secrets::{self, EnvLookup};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    User,
    /// Project-local (`<project>/.claude/settings.local.json`, `claude … -s local`).
    Local(PathBuf),
}

impl Scope {
    pub fn cli(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Local(_) => "local",
        }
    }

    pub fn project(&self) -> Option<PathBuf> {
        match self {
            Self::User => None,
            Self::Local(p) => Some(p.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    PluginInstall {
        id: String,
        scope: Scope,
    },
    PluginEnable {
        id: String,
    },
    PluginDisable {
        id: String,
    },
    /// Project-local `enabledPlugins` entry.
    LocalPluginSet {
        id: String,
        project: PathBuf,
        want: bool,
        actual: Option<bool>,
    },
    McpAdd {
        name: String,
        scope: Scope,
        spec: McpSpec,
    },
    McpReplace {
        name: String,
        scope: Scope,
        spec: McpSpec,
        reason: String,
    },
    McpRemove {
        name: String,
        scope: Scope,
    },
    EnvSet {
        scope: Scope,
        key: String,
        want: String,
        actual: Option<String>,
    },
    SkillMissing {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drift {
    pub kind: String,
    pub name: String,
    pub expected: String,
    pub actual: String,
    pub scope: String,
}

impl Change {
    pub fn to_drift(&self) -> Drift {
        let d = |kind: &str, name: &str, expected: &str, actual: &str, scope: &str| Drift {
            kind: kind.into(),
            name: name.into(),
            expected: expected.into(),
            actual: actual.into(),
            scope: scope.into(),
        };
        let b = |v: bool| if v { "enabled" } else { "disabled" };
        match self {
            Self::PluginInstall { id, scope } => d(
                "plugin_not_installed",
                id,
                "installed",
                "not installed",
                scope.cli(),
            ),
            Self::PluginEnable { id } => d("plugin_disabled", id, "enabled", "disabled", "user"),
            Self::PluginDisable { id } => d("plugin_enabled", id, "disabled", "enabled", "user"),
            Self::LocalPluginSet {
                id, want, actual, ..
            } => d(
                "plugin_mismatch",
                id,
                b(*want),
                actual.map_or("unset", b),
                "local",
            ),
            Self::McpAdd { name, scope, .. } => {
                d("mcp_missing", name, "present", "absent", scope.cli())
            }
            Self::McpReplace {
                name,
                scope,
                reason,
                ..
            } => d("mcp_changed", name, "matches manifest", reason, scope.cli()),
            Self::McpRemove { name, scope } => {
                d("mcp_unexpected", name, "absent", "present", scope.cli())
            }
            Self::EnvSet {
                scope,
                key,
                want,
                actual,
            } => {
                let hide_values = secrets::settings_env_secret(key, want).is_some()
                    || actual
                        .as_deref()
                        .is_some_and(|value| secrets::settings_env_secret(key, value).is_some());
                d(
                    "env_mismatch",
                    key,
                    if hide_values { "<redacted>" } else { want },
                    actual.as_deref().map_or("<unset>", |value| {
                        if hide_values { "<redacted>" } else { value }
                    }),
                    scope.cli(),
                )
            }
            Self::SkillMissing { name } => d("skill_missing", name, "present", "missing", "user"),
        }
    }
}

fn mcp_changes(
    scope: &Scope,
    want: &BTreeMap<String, McpEntry>,
    live: &BTreeMap<String, Value>,
    lookup: &EnvLookup,
    out: &mut Vec<Change>,
) {
    for (name, entry) in want {
        let name = name.clone();
        let scope = scope.clone();
        match (entry, live.get(&name)) {
            (McpEntry::Spec(spec), None) => out.push(Change::McpAdd {
                name,
                scope,
                spec: spec.clone(),
            }),
            (McpEntry::Spec(spec), Some(l)) => {
                if let Some(reason) = spec.mismatch(l, lookup) {
                    out.push(Change::McpReplace {
                        name,
                        scope,
                        spec: spec.clone(),
                        reason,
                    });
                }
            }
            (McpEntry::Toggle(false), Some(_)) => out.push(Change::McpRemove { name, scope }),
            _ => {}
        }
    }
}

fn env_changes(
    scope: &Scope,
    layer: &Layer,
    live: &BTreeMap<String, String>,
    out: &mut Vec<Change>,
) {
    for (key, want) in layer.expected_env() {
        let actual = live.get(&key).cloned();
        if actual.as_deref() != Some(want.as_str()) {
            out.push(Change::EnvSet {
                scope: scope.clone(),
                key,
                want,
                actual,
            });
        }
    }
}

/// Every change needed to bring the machine in line with `r`.
pub fn compute(r: &Resolved, live: &LiveConfig, lookup: &EnvLookup) -> Vec<Change> {
    let mut out = Vec::new();
    for (id, &want) in &r.user.plugins {
        let installed = live.installed_for(id, None).is_some();
        let enabled = live.enabled_plugins.get(id).copied().unwrap_or(false);
        match (want, installed, enabled) {
            (true, false, _) => out.push(Change::PluginInstall {
                id: id.clone(),
                scope: Scope::User,
            }),
            (true, true, false) => out.push(Change::PluginEnable { id: id.clone() }),
            (false, true, true) => out.push(Change::PluginDisable { id: id.clone() }),
            _ => {}
        }
    }
    if let Some(skills) = &r.skills {
        for name in skills {
            if !live.user_skills.iter().any(|s| &s.dir_name == name) {
                out.push(Change::SkillMissing { name: name.clone() });
            }
        }
    }
    mcp_changes(&Scope::User, &r.user.mcp, &live.user_mcp, lookup, &mut out);
    env_changes(&Scope::User, &r.user, &live.env, &mut out);

    if let (Some(rp), Some(lp)) = (&r.project, &live.project) {
        let scope = Scope::Local(rp.path.clone());
        for (id, &want) in &rp.layer.plugins {
            if want && live.installed_for(id, Some(&rp.path)).is_none() {
                out.push(Change::PluginInstall {
                    id: id.clone(),
                    scope: scope.clone(),
                });
            }
            let actual = lp.local_enabled_plugins.get(id).copied();
            if actual != Some(want) {
                out.push(Change::LocalPluginSet {
                    id: id.clone(),
                    project: rp.path.clone(),
                    want,
                    actual,
                });
            }
        }
        mcp_changes(&scope, &rp.layer.mcp, &lp.local_mcp, lookup, &mut out);
        env_changes(&scope, &rp.layer, &lp.local_env, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Manifest;
    use claude_core::live::{InstalledPlugin, LiveProject};
    use serde_json::json;
    use std::path::Path;

    fn installed(id: &str) -> InstalledPlugin {
        InstalledPlugin {
            id: id.into(),
            scope: "user".into(),
            install_path: PathBuf::new(),
            version: None,
            git_commit_sha: None,
            project_path: None,
        }
    }

    #[test]
    fn detects_every_drift_kind() {
        let m = Manifest::parse(
            r#"
[claude]
claude_ai_connectors = "disabled"
skills = ["present", "absent"]
[claude.plugins]
"new@m" = true
"off@m" = true
"on@m" = false
"ok@m" = true
[claude.mcp]
gone = false
[claude.mcp.add]
command = "a"
[claude.mcp.change]
command = "new"
[claude.mcp.same]
command = "s"
"#,
        )
        .unwrap();
        let proj = Path::new("/p");
        let mut live = LiveConfig {
            enabled_plugins: [
                ("off@m".into(), false),
                ("on@m".into(), true),
                ("ok@m".into(), true),
            ]
            .into(),
            installed: vec![installed("off@m"), installed("on@m"), installed("ok@m")],
            user_mcp: [
                ("change".into(), json!({"command": "old"})),
                ("same".into(), json!({"type": "stdio", "command": "s"})),
                ("gone".into(), json!({"command": "g"})),
            ]
            .into(),
            env: [("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "true".into())].into(),
            project: Some(LiveProject {
                path: proj.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("present")).unwrap();
        std::fs::write(
            dir.path().join("present/SKILL.md"),
            "---\nname: present\n---\n",
        )
        .unwrap();
        live.user_skills = claude_core::skill::scan_skills_dir(dir.path());

        let r = m.resolve(None, None, Path::new("/h"));
        let kinds: Vec<(String, String)> = compute(&r, &live, &|_| None)
            .iter()
            .map(|c| c.to_drift())
            .map(|d| (d.kind, d.name))
            .collect();
        let expect = [
            ("plugin_not_installed", "new@m"),
            ("plugin_disabled", "off@m"),
            ("plugin_enabled", "on@m"),
            ("skill_missing", "absent"),
            ("mcp_missing", "add"),
            ("mcp_changed", "change"),
            ("mcp_unexpected", "gone"),
            ("env_mismatch", "ENABLE_CLAUDEAI_MCP_SERVERS"),
        ];
        assert_eq!(kinds, expect.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[test]
    fn project_layer_changes() {
        let m = Manifest::parse(
            "[project.p]\npath = \"/p\"\nclaude_ai_connectors = \"enabled\"\n[project.p.plugins]\n\"x@m\" = true\n[project.p.mcp.l]\ncommand = \"l\"\n",
        )
        .unwrap();
        let live = LiveConfig {
            installed: vec![installed("x@m")],
            project: Some(LiveProject {
                path: "/p".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let r = m.resolve(None, Some(Path::new("/p")), Path::new("/h"));
        let changes = compute(&r, &live, &|_| None);
        let drifts: Vec<Drift> = changes.iter().map(Change::to_drift).collect();
        assert_eq!(drifts.len(), 3, "{drifts:?}");
        assert!(drifts.iter().all(|d| d.scope == "local"));
        assert_eq!(drifts[0].kind, "plugin_mismatch");
        assert_eq!(drifts[1].kind, "mcp_missing");
        assert_eq!(drifts[2].expected, "true");
    }

    #[test]
    fn in_sync_has_no_changes() {
        let m = Manifest::parse("[claude.plugins]\n\"a@m\" = true\n").unwrap();
        let live = LiveConfig {
            enabled_plugins: [("a@m".into(), true)].into(),
            installed: vec![installed("a@m")],
            ..Default::default()
        };
        assert!(compute(&m.resolve(None, None, Path::new("/h")), &live, &|_| None).is_empty());
    }
}
