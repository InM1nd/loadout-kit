//! `loadout plan`: deterministic, unidirectional (manifest → machine) actions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use claude_core::ClaudePaths;
use claude_core::live::LiveConfig;
use claude_core::paths::project_settings_local;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::drift::{self, Change, Scope};
use crate::manifest::Resolved;
use crate::secrets::EnvLookup;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    PluginInstall {
        plugin: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
    },
    PluginEnable {
        plugin: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
    },
    PluginDisable {
        plugin: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
    },
    /// `spec` keeps `${VAR}` references for Claude Code to resolve at runtime.
    McpAddJson {
        name: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
        spec: Value,
    },
    McpRemove {
        name: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<PathBuf>,
    },
    /// Merge keys into `settings.json` `env` (other keys untouched).
    SettingsEnvUpdate {
        path: PathBuf,
        set: BTreeMap<String, String>,
    },
    /// Merge `enabledPlugins` / `env` into `<project>/.claude/settings.local.json`.
    ProjectLocalSettingsWrite {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        enabled_plugins: BTreeMap<String, bool>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

impl Action {
    fn rank(&self) -> u8 {
        match self {
            Self::PluginInstall { .. } => 0,
            Self::PluginEnable { .. } => 1,
            Self::PluginDisable { .. } => 2,
            Self::McpRemove { .. } => 3,
            Self::McpAddJson { .. } => 4,
            Self::SettingsEnvUpdate { .. } => 5,
            Self::ProjectLocalSettingsWrite { .. } => 6,
        }
    }

    pub fn describe(&self) -> String {
        let at = |p: &Option<PathBuf>| {
            p.as_ref()
                .map(|p| format!(" in {}", p.display()))
                .unwrap_or_default()
        };
        match self {
            Self::PluginInstall {
                plugin,
                scope,
                project,
            } => format!("plugin_install  {plugin} (scope {scope}{})", at(project)),
            Self::PluginEnable {
                plugin,
                scope,
                project,
            } => format!("plugin_enable   {plugin} (scope {scope}{})", at(project)),
            Self::PluginDisable {
                plugin,
                scope,
                project,
            } => format!("plugin_disable  {plugin} (scope {scope}{})", at(project)),
            Self::McpAddJson {
                name,
                scope,
                project,
                spec,
            } => format!(
                "mcp_add_json    {name} (scope {scope}{}) {spec}",
                at(project)
            ),
            Self::McpRemove {
                name,
                scope,
                project,
            } => format!("mcp_remove      {name} (scope {scope}{})", at(project)),
            Self::SettingsEnvUpdate { path, set } => {
                format!("settings_env_update {} {}", path.display(), fmt_map(set))
            }
            Self::ProjectLocalSettingsWrite {
                path,
                enabled_plugins,
                env,
            } => format!(
                "project_local_settings_write {} enabledPlugins={} env={}",
                path.display(),
                fmt_map(enabled_plugins),
                fmt_map(env)
            ),
        }
    }
}

fn fmt_map<V: std::fmt::Display>(m: &BTreeMap<String, V>) -> String {
    let inner: Vec<String> = m.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{{{}}}", inner.join(", "))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub host: Option<String>,
    pub project: Option<String>,
    pub actions: Vec<Action>,
    pub notes: Vec<String>,
}

/// Project-local `enabledPlugins` and `env` to merge.
type LocalSettings = (BTreeMap<String, bool>, BTreeMap<String, String>);

pub const SESSION_NOTE: &str =
    "Changes take effect in new Claude Code sessions; restart running sessions.";

pub fn build(r: &Resolved, live: &LiveConfig, paths: &ClaudePaths, lookup: &EnvLookup) -> Plan {
    let mut actions = Vec::new();
    let mut notes: Vec<String> = r.warnings.clone();
    let mut user_env = BTreeMap::new();
    let mut local: BTreeMap<PathBuf, LocalSettings> = BTreeMap::new();
    let spec_json = |s: &crate::manifest::McpSpec| s.to_claude_json(None).unwrap_or(Value::Null);

    for c in drift::compute(r, live, lookup) {
        match c {
            Change::PluginInstall { id, scope } => actions.push(Action::PluginInstall {
                plugin: id,
                scope: scope.cli().into(),
                project: scope.project(),
            }),
            Change::PluginEnable { id } => actions.push(Action::PluginEnable { plugin: id, scope: "user".into(), project: None }),
            Change::PluginDisable { id } => actions.push(Action::PluginDisable { plugin: id, scope: "user".into(), project: None }),
            Change::LocalPluginSet { id, project, want, .. } => {
                local.entry(project).or_default().0.insert(id, want);
            }
            Change::McpAdd { name, scope, spec } => actions.push(Action::McpAddJson {
                name,
                scope: scope.cli().into(),
                project: scope.project(),
                spec: spec_json(&spec),
            }),
            Change::McpReplace { name, scope, spec, .. } => {
                actions.push(Action::McpRemove { name: name.clone(), scope: scope.cli().into(), project: scope.project() });
                actions.push(Action::McpAddJson { name, scope: scope.cli().into(), project: scope.project(), spec: spec_json(&spec) });
            }
            Change::McpRemove { name, scope } => {
                actions.push(Action::McpRemove { name, scope: scope.cli().into(), project: scope.project() })
            }
            Change::EnvSet { scope: Scope::User, key, want, .. } => {
                user_env.insert(key, want);
            }
            Change::EnvSet { scope: Scope::Local(p), key, want, .. } => {
                local.entry(p).or_default().1.insert(key, want);
            }
            Change::SkillMissing { name } => notes.push(format!(
                "skill `{name}` is missing from ~/.claude/skills; loadout v1 does not install skills — add it manually"
            )),
        }
    }
    if !user_env.is_empty() {
        actions.push(Action::SettingsEnvUpdate {
            path: paths.settings.clone(),
            set: user_env,
        });
    }
    for (project, (enabled_plugins, env)) in local {
        actions.push(Action::ProjectLocalSettingsWrite {
            path: project_settings_local(&project),
            enabled_plugins,
            env,
        });
    }
    actions.sort_by_key(Action::rank);

    if !live.claude_ai_connectors.is_empty() {
        notes.push(format!(
            "claude.ai connectors are read-only ({}); loadout only toggles ENABLE_CLAUDEAI_MCP_SERVERS",
            live.claude_ai_connectors.join(", ")
        ));
    }
    if !actions.is_empty() {
        notes.push(SESSION_NOTE.into());
    }
    Plan {
        host: r.host.clone(),
        project: r.project.as_ref().map(|p| p.path.display().to_string()),
        actions,
        notes,
    }
}

pub fn render_text(p: &Plan) -> String {
    let mut s = String::new();
    if p.actions.is_empty() {
        s.push_str("loadout plan: nothing to do — machine matches manifest\n");
    } else {
        s.push_str(&format!("loadout plan: {} action(s)\n", p.actions.len()));
        for (i, a) in p.actions.iter().enumerate() {
            s.push_str(&format!("  {:>2}. {}\n", i + 1, a.describe()));
        }
    }
    for n in &p.notes {
        s.push_str(&format!("note: {n}\n"));
    }
    s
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
    fn plan_is_ordered_and_deterministic() {
        let m = Manifest::parse(
            r#"
[claude]
claude_ai_connectors = "disabled"
[claude.plugins]
"new@m" = true
"off@m" = true
"on@m" = false
[claude.mcp]
gone = false
[claude.mcp.change]
command = "new"
env = { TOKEN = "${TOKEN}" }
[project.p]
path = "/p"
[project.p.plugins]
"loc@m" = true
[project.p.env]
X = "1"
"#,
        )
        .unwrap();
        let live = LiveConfig {
            enabled_plugins: [("off@m".into(), false), ("on@m".into(), true)].into(),
            installed: vec![installed("off@m"), installed("on@m"), installed("loc@m")],
            user_mcp: [
                ("change".into(), json!({"command": "old"})),
                ("gone".into(), json!({"command": "g"})),
            ]
            .into(),
            claude_ai_connectors: vec!["claude.ai Gmail".into()],
            project: Some(LiveProject {
                path: "/p".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let paths = ClaudePaths::from_home("/h");
        let r = m.resolve(None, Some(Path::new("/p")), Path::new("/h"));
        let plan = build(&r, &live, &paths, &|_| None);
        let names: Vec<String> = plan
            .actions
            .iter()
            .map(|a| {
                serde_json::to_value(a).unwrap()["action"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            names,
            [
                "plugin_install",
                "plugin_enable",
                "plugin_disable",
                "mcp_remove",
                "mcp_remove",
                "mcp_add_json",
                "settings_env_update",
                "project_local_settings_write"
            ]
        );
        // ${VAR} stays unexpanded in the plan.
        let add = plan
            .actions
            .iter()
            .find(|a| matches!(a, Action::McpAddJson { .. }))
            .unwrap();
        assert_eq!(
            serde_json::to_value(add).unwrap()["spec"]["env"]["TOKEN"],
            "${TOKEN}"
        );
        assert!(
            plan.notes
                .iter()
                .any(|n| n.contains("claude.ai connectors are read-only"))
        );
        assert!(plan.notes.iter().any(|n| n == SESSION_NOTE));
        assert_eq!(build(&r, &live, &paths, &|_| None), plan);
        let Action::ProjectLocalSettingsWrite {
            path,
            enabled_plugins,
            env,
        } = plan.actions.last().unwrap()
        else {
            panic!()
        };
        assert_eq!(path, &PathBuf::from("/p/.claude/settings.local.json"));
        assert!(enabled_plugins["loc@m"]);
        assert_eq!(env["X"], "1");
    }
}
