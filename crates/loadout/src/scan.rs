//! Static inventory of what Claude Code loads into every session.

use std::fs;
use std::path::{Path, PathBuf};

use claude_core::live::LiveConfig;
use claude_core::{ClaudePaths, fsutil, plugin, tokens};
use serde::Serialize;

use crate::manifest::McpSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Static,
    Probed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub provider: &'static str,
    pub kind: String,
    pub name: String,
    pub always_on_tokens: u64,
    pub source: Source,
    pub confidence: Confidence,
    pub status: String,
    pub detail: String,
    /// Component version key for the probe-cache fingerprint (active items only).
    #[serde(skip)]
    pub component: Option<String>,
}

impl Item {
    fn new(
        kind: &str,
        name: &str,
        tokens: u64,
        confidence: Confidence,
        status: &str,
        detail: String,
    ) -> Self {
        Self {
            provider: "claude",
            kind: kind.into(),
            name: name.into(),
            always_on_tokens: tokens,
            source: Source::Static,
            confidence,
            status: status.into(),
            detail,
            component: None,
        }
    }
}

/// A configured MCP server and the scope it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub name: String,
    pub scope: &'static str,
    pub spec: McpSpec,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inventory {
    pub items: Vec<Item>,
    pub servers: Vec<Server>,
}

impl Inventory {
    /// sha256 over active component versions: the probe-cache key.
    pub fn fingerprint(&self) -> String {
        let mut parts: Vec<&str> = self
            .items
            .iter()
            .filter_map(|i| i.component.as_deref())
            .collect();
        parts.sort_unstable();
        fsutil::sha256_hex(parts.join("\n").as_bytes())
    }
}

/// Frontmatter tokens of a plugin's skills, agents and commands.
fn plugin_tokens(root: &Path) -> (u64, String) {
    let c = plugin::components(root);
    (
        c.always_on_tokens,
        format!(
            "{} skills, {} agents, {} commands",
            c.skills.len(),
            c.agents,
            c.commands
        ),
    )
}

fn memory_files(paths: &ClaudePaths, project: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out = vec![("~/.claude/CLAUDE.md".to_string(), paths.global_claude_md())];
    if let Some(p) = project {
        // shortcut: parent-directory CLAUDE.md files and nested @imports
        // (other than @AGENTS.md) are not followed.
        for rel in [
            "CLAUDE.md",
            "CLAUDE.local.md",
            ".claude/CLAUDE.md",
            "AGENTS.md",
        ] {
            out.push((rel.to_string(), p.join(rel)));
        }
    }
    out
}

pub fn scan(live: &LiveConfig, paths: &ClaudePaths) -> Inventory {
    let mut inv = Inventory::default();
    let project = live.project.as_ref().map(|p| p.path.as_path());

    for (id, enabled) in live.effective_enabled_plugins() {
        let Some(inst) = live.installed_for(&id, project) else {
            inv.items.push(Item::new(
                "plugin",
                &id,
                0,
                Confidence::High,
                "not_installed",
                "enabled in settings but not installed".into(),
            ));
            continue;
        };
        let version = inst.version.as_deref().unwrap_or("?");
        if !enabled {
            inv.items.push(Item::new(
                "plugin",
                &id,
                0,
                Confidence::High,
                "disabled",
                format!("v{version} ({})", inst.scope),
            ));
            continue;
        }
        let (tok, detail) = plugin_tokens(&inst.install_path);
        let mut item = Item::new(
            "plugin",
            &id,
            tok,
            Confidence::Low,
            "ok",
            format!(
                "v{version} ({}); {detail}; hooks/MCP not counted statically",
                inst.scope
            ),
        );
        item.component = Some(format!("plugin:{id}@{}", inst.version_key()));
        inv.items.push(item);
    }

    let project_skills = live
        .project
        .iter()
        .flat_map(|p| p.skills.iter().map(|s| (s, "project")));
    for (s, scope) in live
        .user_skills
        .iter()
        .map(|s| (s, "user"))
        .chain(project_skills)
    {
        let name = if scope == "user" {
            s.dir_name.clone()
        } else {
            format!("project:{}", s.dir_name)
        };
        let mut item = Item::new(
            "skill",
            &name,
            s.always_on_tokens(),
            Confidence::Medium,
            "ok",
            format!("{scope} skill frontmatter"),
        );
        item.component = Some(format!("skill:{name}:{}", s.sha256));
        inv.items.push(item);
    }

    let files: Vec<(String, PathBuf, String)> = memory_files(paths, project)
        .into_iter()
        .filter_map(|(label, p)| fs::read_to_string(&p).ok().map(|t| (label, p, t)))
        .collect();
    let agents_imported = files
        .iter()
        .any(|(l, _, t)| l != "AGENTS.md" && t.contains("@AGENTS.md"));
    for (label, path, text) in &files {
        let loaded = label != "AGENTS.md" || agents_imported;
        let mut item = if loaded {
            Item::new(
                "memory",
                label,
                tokens::estimate(text),
                Confidence::Medium,
                "ok",
                path.display().to_string(),
            )
        } else {
            Item::new(
                "memory",
                label,
                0,
                Confidence::Medium,
                "not_loaded",
                "not imported from CLAUDE.md (@AGENTS.md); Claude Code ignores it".into(),
            )
        };
        if loaded {
            item.component = Some(format!(
                "memory:{label}:{}",
                fsutil::sha256_hex(text.as_bytes())
            ));
        }
        inv.items.push(item);
    }

    let mut servers: Vec<Server> = live
        .user_mcp
        .iter()
        .map(|(n, v)| Server {
            name: n.clone(),
            scope: "user",
            spec: McpSpec::from_live(v),
        })
        .collect();
    if let Some(p) = &live.project {
        servers.extend(p.local_mcp.iter().map(|(n, v)| Server {
            name: n.clone(),
            scope: "local",
            spec: McpSpec::from_live(v),
        }));
        servers.extend(p.mcp_json.iter().map(|(n, v)| Server {
            name: n.clone(),
            scope: "project",
            spec: McpSpec::from_live(v),
        }));
    }
    for s in &servers {
        let mut item = Item::new(
            "mcp",
            &s.name,
            0,
            Confidence::Low,
            "ok",
            format!(
                "{} scope; tool schemas counted only by `loadout probe`",
                s.scope
            ),
        );
        let spec_json = serde_json::to_string(&s.spec).unwrap_or_default();
        item.component = Some(format!(
            "mcp:{}:{}:{}",
            s.scope,
            s.name,
            fsutil::sha256_hex(spec_json.as_bytes())
        ));
        inv.items.push(item);
    }
    inv.servers = servers;

    let mut env = live.env.clone();
    if let Some(p) = &live.project {
        env.extend(p.env.clone());
    }
    let connectors_on =
        env.get(crate::manifest::CONNECTORS_ENV).map(String::as_str) != Some("false");
    for c in &live.claude_ai_connectors {
        let status = if connectors_on { "enabled" } else { "disabled" };
        let mut item = Item::new(
            "claude_ai_connector",
            c,
            0,
            Confidence::Low,
            status,
            "read-only: managed in claude.ai, not by loadout".into(),
        );
        item.component = Some(format!("connector:{c}:{status}"));
        inv.items.push(item);
    }
    inv
}
