//! `loadout import`: read the live config (read-only) and propose a
//! `loadout.toml`. Never writes; literal secrets are redacted to `${VAR}`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;
use claude_core::live::LiveConfig;
use serde_json::Value;

use crate::ctx::Ctx;
use crate::manifest::{
    Budget, CONNECTORS_ENV, ClaudeSection, ConnectorMode, HostOverride, Manifest, McpEntry,
    McpSpec, ProjectOverride,
};
use crate::scan;
use crate::secrets::{self, Redaction};

pub struct ImportResult {
    pub manifest: Manifest,
    pub toml: String,
    pub redactions: Vec<Redaction>,
    /// Human-readable warnings (omitted values, etc.).
    pub warnings: Vec<String>,
}

fn connectors(env: &BTreeMap<String, String>) -> Option<ConnectorMode> {
    Some(match env.get(CONNECTORS_ENV).map(String::as_str) {
        Some("false") | Some("0") => ConnectorMode::Disabled,
        Some(_) => ConnectorMode::Enabled,
        None => ConnectorMode::ReportOnly,
    })
}

/// Settings env minus the connector toggle; secret-looking values are omitted
/// (settings.json env is written verbatim, so `${VAR}` would not work there).
fn clean_env(
    env: &BTreeMap<String, String>,
    scope: &str,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, _)| k.as_str() != CONNECTORS_ENV)
        .filter(|(k, v)| {
            let secret = secrets::settings_env_secret(k, v).is_some();
            if secret {
                warnings.push(format!(
                    "omitted {scope} env `{k}`: value looks like a secret"
                ));
            }
            !secret
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn mcp(
    servers: &BTreeMap<String, Value>,
    redactions: &mut Vec<Redaction>,
) -> BTreeMap<String, McpEntry> {
    servers
        .iter()
        .map(|(name, v)| {
            let mut spec = McpSpec::from_live(v);
            redactions.extend(secrets::redact_spec(name, &mut spec));
            (name.clone(), McpEntry::Spec(spec))
        })
        .collect()
}

fn round_up(n: u64, step: u64) -> u64 {
    n.div_ceil(step).max(1) * step
}

pub fn build(ctx: &Ctx, host: Option<&str>, project: Option<&Path>) -> Result<ImportResult> {
    let project = project.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let live = LiveConfig::load(&ctx.paths, project.as_deref())?;
    let mut redactions = Vec::new();
    let mut warnings = Vec::new();

    let estimate: u64 = scan::scan(&live, &ctx.paths)
        .items
        .iter()
        .map(|i| i.always_on_tokens)
        .sum();
    let mut m = Manifest {
        budget: Budget {
            max_always_on_tokens: Some(round_up(estimate * 3 / 2, 1000)),
            warn_always_on_tokens: Some(round_up(estimate * 6 / 5, 1000)),
        },
        claude: ClaudeSection {
            claude_ai_connectors: connectors(&live.env),
            skills: Some(
                live.user_skills
                    .iter()
                    .map(|s| s.dir_name.clone())
                    .collect::<BTreeSet<_>>(),
            ),
            plugins: live.enabled_plugins.clone(),
            env: clean_env(&live.env, "settings.json", &mut warnings),
            mcp: BTreeMap::new(),
        },
        ..Default::default()
    };
    let user_mcp = mcp(&live.user_mcp, &mut redactions);
    // MCP commands are usually absolute, machine-specific paths: with --host
    // they go under [host.<name>.mcp].
    match host {
        Some(h) => {
            m.host.insert(
                h.to_owned(),
                HostOverride {
                    mcp: user_mcp,
                    ..Default::default()
                },
            );
        }
        None => m.claude.mcp = user_mcp,
    }
    if let (Some(path), Some(lp)) = (&project, &live.project) {
        let name = path
            .file_name()
            .map_or("project".into(), |n| n.to_string_lossy().into_owned());
        let local_connectors = lp
            .local_env
            .contains_key(CONNECTORS_ENV)
            .then(|| connectors(&lp.local_env))
            .flatten();
        m.project.insert(
            name,
            ProjectOverride {
                path: Some(path.display().to_string()),
                claude_ai_connectors: local_connectors,
                plugins: lp.local_enabled_plugins.clone(),
                env: clean_env(&lp.local_env, "settings.local.json", &mut warnings),
                mcp: mcp(&lp.local_mcp, &mut redactions),
            },
        );
        if !lp.mcp_json.is_empty() {
            warnings.push(format!(
                "{} server(s) in {}/.mcp.json are version-controlled project config and were not imported",
                lp.mcp_json.len(),
                path.display()
            ));
        }
    }

    let mut toml = String::from(
        "# loadout.toml — proposed by `loadout import` from the live Claude Code config.\n\
         # Review before committing. Budgets are 1.2x/1.5x the current static estimate.\n",
    );
    for r in &redactions {
        toml.push_str(&format!(
            "# redacted: mcp.{}.{}.{} -> ${{{}}} (export {} before `loadout apply`)\n",
            r.server, r.field, r.key, r.var, r.var
        ));
    }
    toml.push('\n');
    toml.push_str(&m.to_toml()?);
    Ok(ImportResult {
        manifest: m,
        toml,
        redactions,
        warnings,
    })
}

/// Unified diff from the existing manifest to the proposal.
pub fn diff(current: &str, proposed: &str, name: &str) -> String {
    similar::TextDiff::from_lines(current, proposed)
        .unified_diff()
        .context_radius(3)
        .header(&format!("{name} (current)"), &format!("{name} (proposed)"))
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockRunner;
    use claude_core::ClaudePaths;
    use serde_json::json;
    use std::fs;

    fn write(p: &Path, v: Value) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, serde_json::to_string(&v).unwrap()).unwrap();
    }

    #[test]
    fn imports_redacts_and_roundtrips() {
        let home = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let proj_path = fs::canonicalize(proj.path()).unwrap();
        let paths = ClaudePaths::from_home(home.path());
        write(
            &paths.settings,
            json!({"enabledPlugins": {"a@m": true, "b@m": false}, "env": {"ENABLE_CLAUDEAI_MCP_SERVERS": "false", "LEAK": "sk-abcdefghijklmnopqrstuvwxyz", "OK": "1"}}),
        );
        write(
            &paths.claude_json,
            json!({
                "mcpServers": {
                    "gh": {"type": "http", "url": "https://x/mcp", "headers": {"Authorization": "Bearer ghp_abcdefghijklmnopqrstuvwxyz0123"}},
                    "vqa": {"type": "stdio", "command": "/usr/bin/node", "args": ["/opt/i.js"], "env": {"PLAYWRIGHT_BROWSERS_PATH": "/pw", "API_KEY": "plain"}}
                },
                "projects": {proj_path.to_string_lossy(): {"mcpServers": {"l": {"command": "l", "env": {"TOKEN": "t0ken"}}}}}
            }),
        );
        fs::create_dir_all(home.path().join(".claude/skills/adapt")).unwrap();
        fs::write(
            home.path().join(".claude/skills/adapt/SKILL.md"),
            "---\nname: adapt\ndescription: d\n---\n",
        )
        .unwrap();

        let runner = MockRunner::default();
        let ctx = Ctx {
            paths,
            runner: &runner,
            env: Default::default(),
        };
        let claude_json_before = fs::read(&ctx.paths.claude_json).unwrap();
        let r = build(&ctx, Some("devbox"), Some(proj.path())).unwrap();
        assert_eq!(
            fs::read(&ctx.paths.claude_json).unwrap(),
            claude_json_before
        );

        let vars: Vec<&str> = r.redactions.iter().map(|x| x.var.as_str()).collect();
        assert_eq!(vars, ["GH_AUTHORIZATION", "API_KEY", "TOKEN"]);
        assert!(!r.toml.contains("ghp_"), "{}", r.toml);
        assert!(!r.toml.contains("sk-abc"));
        assert!(!r.toml.contains("t0ken"));
        assert!(r.toml.contains("Bearer ${GH_AUTHORIZATION}"));
        assert!(
            r.toml
                .contains("# redacted: mcp.gh.headers.Authorization -> ${GH_AUTHORIZATION}")
        );
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);

        let m = Manifest::parse(&r.toml).unwrap();
        assert_eq!(m, r.manifest);
        assert!(secrets::lint(&m).is_empty(), "{:?}", secrets::lint(&m));
        assert_eq!(m.claude.claude_ai_connectors, Some(ConnectorMode::Disabled));
        assert_eq!(m.claude.plugins.len(), 2);
        assert!(m.claude.mcp.is_empty());
        assert_eq!(m.host["devbox"].mcp.len(), 2);
        assert_eq!(m.claude.env.keys().collect::<Vec<_>>(), ["OK"]);
        let p = m.project.values().next().unwrap();
        assert_eq!(p.path.as_deref(), Some(proj_path.to_str().unwrap()));
        assert!(p.mcp.contains_key("l"));
    }

    #[test]
    fn diff_is_unified() {
        let d = diff("a\nb\n", "a\nc\n", "loadout.toml");
        assert!(d.contains("--- loadout.toml (current)"));
        assert!(d.contains("-b\n"));
        assert!(d.contains("+c\n"));
        assert_eq!(diff("same\n", "same\n", "x"), "");
    }
}
