//! Read-only view of the live Claude Code configuration on a machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

use crate::fsutil::read_json;
use crate::paths::{self, ClaudePaths};
use crate::skill::{self, SkillInfo};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
    pub id: String,
    pub scope: String,
    pub install_path: PathBuf,
    pub version: Option<String>,
    pub git_commit_sha: Option<String>,
    pub project_path: Option<PathBuf>,
}

impl InstalledPlugin {
    /// Component version used as a probe-cache key.
    pub fn version_key(&self) -> String {
        format!(
            "{}+{}",
            self.version.as_deref().unwrap_or("?"),
            self.git_commit_sha.as_deref().unwrap_or("?")
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveProject {
    pub path: PathBuf,
    /// `<project>/.claude/settings.local.json` (raw, if present).
    pub local_settings: Option<Value>,
    /// `enabledPlugins` from `.claude/settings.json` overlaid by `settings.local.json`.
    pub enabled_plugins: BTreeMap<String, bool>,
    /// `enabledPlugins` from `settings.local.json` only (what loadout manages).
    pub local_enabled_plugins: BTreeMap<String, bool>,
    /// `env` from `settings.local.json` only.
    pub local_env: BTreeMap<String, String>,
    /// Effective project env (`settings.json` overlaid by `settings.local.json`).
    pub env: BTreeMap<String, String>,
    /// Local-scope MCP servers from `~/.claude.json` `projects[<path>].mcpServers`.
    pub local_mcp: BTreeMap<String, Value>,
    /// Project-scope MCP servers from `<project>/.mcp.json`.
    pub mcp_json: BTreeMap<String, Value>,
    pub skills: Vec<SkillInfo>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveConfig {
    pub enabled_plugins: BTreeMap<String, bool>,
    pub env: BTreeMap<String, String>,
    pub installed: Vec<InstalledPlugin>,
    pub user_mcp: BTreeMap<String, Value>,
    /// claude.ai connectors seen by this account (`claudeAiMcpEverConnected`).
    pub claude_ai_connectors: Vec<String>,
    pub user_skills: Vec<SkillInfo>,
    pub project: Option<LiveProject>,
}

fn obj<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Map<String, Value>> {
    v?.get(key)?.as_object()
}

fn bool_map(v: Option<&Value>, key: &str) -> BTreeMap<String, bool> {
    obj(v, key)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                .collect()
        })
        .unwrap_or_default()
}

fn string_map(v: Option<&Value>, key: &str) -> BTreeMap<String, String> {
    obj(v, key)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn value_map(v: Option<&Value>, key: &str) -> BTreeMap<String, Value> {
    obj(v, key)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn parse_installed(v: Option<&Value>) -> Vec<InstalledPlugin> {
    let mut out = Vec::new();
    let Some(plugins) = obj(v, "plugins") else {
        return out;
    };
    for (id, entries) in plugins {
        // v2 is `id -> [entry]`; v1 was `id -> entry`.
        let list: Vec<&Value> = match entries {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        };
        for e in list {
            let s = |k: &str| e.get(k).and_then(Value::as_str).map(str::to_owned);
            out.push(InstalledPlugin {
                id: id.clone(),
                scope: s("scope").unwrap_or_else(|| "user".into()),
                install_path: s("installPath").map(PathBuf::from).unwrap_or_default(),
                version: s("version"),
                git_commit_sha: s("gitCommitSha"),
                project_path: s("projectPath").map(PathBuf::from),
            });
        }
    }
    out
}

impl LiveConfig {
    /// Load everything loadout needs. Missing files are treated as empty.
    pub fn load(paths: &ClaudePaths, project: Option<&Path>) -> Result<Self> {
        let settings = read_json(&paths.settings)?;
        let claude_json = read_json(&paths.claude_json)?;
        let installed = read_json(&paths.installed_plugins)?;

        let connectors = claude_json
            .as_ref()
            .and_then(|j| j.get("claudeAiMcpEverConnected"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let project = match project {
            Some(p) => Some(load_project(p, claude_json.as_ref())?),
            None => None,
        };

        Ok(Self {
            enabled_plugins: bool_map(settings.as_ref(), "enabledPlugins"),
            env: string_map(settings.as_ref(), "env"),
            installed: parse_installed(installed.as_ref()),
            user_mcp: value_map(claude_json.as_ref(), "mcpServers"),
            claude_ai_connectors: connectors,
            user_skills: skill::scan_skills_dir(&paths.skills_dir),
            project,
        })
    }

    /// Installation that applies in `project` (local/project scope wins over user).
    pub fn installed_for(&self, id: &str, project: Option<&Path>) -> Option<&InstalledPlugin> {
        let candidates = || self.installed.iter().filter(move |p| p.id == id);
        project
            .and_then(|proj| {
                candidates().find(|p| p.scope != "user" && p.project_path.as_deref() == Some(proj))
            })
            .or_else(|| candidates().find(|p| p.scope == "user"))
    }

    /// Effective enabled state: user settings overlaid by project settings.
    pub fn effective_enabled_plugins(&self) -> BTreeMap<String, bool> {
        let mut m = self.enabled_plugins.clone();
        if let Some(p) = &self.project {
            m.extend(p.enabled_plugins.clone());
        }
        m
    }
}

fn load_project(path: &Path, claude_json: Option<&Value>) -> Result<LiveProject> {
    let shared = read_json(&paths::project_settings(path))?;
    let local = read_json(&paths::project_settings_local(path))?;
    let mut enabled_plugins = bool_map(shared.as_ref(), "enabledPlugins");
    let local_enabled_plugins = bool_map(local.as_ref(), "enabledPlugins");
    enabled_plugins.extend(local_enabled_plugins.clone());
    let local_env = string_map(local.as_ref(), "env");
    let mut env = string_map(shared.as_ref(), "env");
    env.extend(local_env.clone());
    let key = path.to_string_lossy();
    let project_entry = claude_json
        .and_then(|j| j.get("projects"))
        .and_then(|p| p.get(key.as_ref()));
    let mcp_json = read_json(&path.join(".mcp.json"))?;
    Ok(LiveProject {
        path: path.to_path_buf(),
        local_settings: local,
        enabled_plugins,
        local_enabled_plugins,
        local_env,
        env,
        local_mcp: value_map(project_entry, "mcpServers"),
        mcp_json: value_map(mcp_json.as_ref(), "mcpServers"),
        skills: skill::scan_skills_dir(&path.join(".claude").join("skills")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(p: &Path, v: &Value) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, serde_json::to_string(v).unwrap()).unwrap();
    }

    #[test]
    fn loads_user_and_project_layers() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let paths = ClaudePaths::from_home(home.path());
        write(
            &paths.settings,
            &json!({"enabledPlugins": {"a@m": true, "b@m": false}, "env": {"X": "1"}}),
        );
        write(
            &paths.installed_plugins,
            &json!({"version": 2, "plugins": {
                "a@m": [{"scope": "user", "installPath": "/p/a", "version": "1.0", "gitCommitSha": "abc"}],
                "b@m": [{"scope": "local", "installPath": "/p/b", "projectPath": proj.path()}]
            }}),
        );
        write(
            &paths.claude_json,
            &json!({
                "mcpServers": {"s": {"type": "stdio", "command": "x"}},
                "claudeAiMcpEverConnected": ["claude.ai Gmail"],
                "projects": {proj.path().to_string_lossy(): {"mcpServers": {"l": {"command": "y"}}}}
            }),
        );
        write(
            &paths::project_settings_local(proj.path()),
            &json!({"enabledPlugins": {"b@m": true}, "env": {"Y": "2"}}),
        );

        let live = LiveConfig::load(&paths, Some(proj.path())).unwrap();
        assert!(live.enabled_plugins["a@m"]);
        assert_eq!(live.env["X"], "1");
        assert_eq!(live.user_mcp.len(), 1);
        assert_eq!(live.claude_ai_connectors, vec!["claude.ai Gmail"]);
        let p = live.project.as_ref().unwrap();
        assert_eq!(p.local_env["Y"], "2");
        assert!(p.local_mcp.contains_key("l"));
        assert!(live.effective_enabled_plugins()["b@m"]);
        assert_eq!(
            live.installed_for("a@m", None).unwrap().version_key(),
            "1.0+abc"
        );
        assert!(live.installed_for("b@m", None).is_none());
        assert!(live.installed_for("b@m", Some(proj.path())).is_some());
    }

    #[test]
    fn missing_files_are_empty() {
        let home = tempfile::tempdir().unwrap();
        let live = LiveConfig::load(&ClaudePaths::from_home(home.path()), None).unwrap();
        assert_eq!(live, LiveConfig::default());
    }
}
