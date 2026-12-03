//! `loadout check`: offline budget, drift, MCP health and secret report.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use claude_core::live::LiveConfig;
use serde::Serialize;

use crate::ctx::Ctx;
use crate::drift::{self, Drift};
use crate::health::{self, McpHealth};
use crate::manifest::{Manifest, McpEntry, Resolved};
use crate::probe::ProbeCache;
use crate::scan::{self, Confidence, Item, Source};
use crate::secrets::{self, SecretError};

pub const SCHEMA_VERSION: u32 = 1;

/// Ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warn,
    OverBudget,
    Drift,
    Error,
}

impl Status {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Ok | Self::Warn => 0,
            Self::Error => 1,
            Self::Drift => 2,
            Self::OverBudget => 3,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::OverBudget => "over_budget",
            Self::Drift => "drift",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
    pub schema_version: u32,
    pub host: Option<String>,
    pub project: Option<String>,
    pub budget_tokens: Option<u64>,
    pub warn_tokens: Option<u64>,
    pub estimated_always_on_tokens: u64,
    pub status: Status,
    pub fingerprint: String,
    pub items: Vec<Item>,
    pub drifts: Vec<Drift>,
    pub mcp_health: Vec<McpHealth>,
    pub secret_errors: Vec<SecretError>,
    pub warnings: Vec<String>,
}

pub struct CheckInput<'a> {
    pub manifest: Option<&'a Manifest>,
    pub host: Option<&'a str>,
    pub project: Option<&'a Path>,
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn item_kind(drift_kind: &str) -> &str {
    drift_kind.split('_').next().unwrap_or(drift_kind)
}

fn mark_managed(items: &mut [Item], r: &Resolved) {
    let project_plugins = r.project.iter().flat_map(|p| p.layer.plugins.keys());
    let plugins: BTreeSet<&String> = r.user.plugins.keys().chain(project_plugins).collect();
    let project_mcp = r.project.iter().flat_map(|p| p.layer.mcp.keys());
    let mcp: BTreeSet<&String> = r.user.mcp.keys().chain(project_mcp).collect();
    for it in items.iter_mut().filter(|i| i.status == "ok") {
        let managed = match it.kind.as_str() {
            "plugin" => plugins.contains(&it.name),
            "mcp" => mcp.contains(&it.name),
            "skill" => {
                it.name.starts_with("project:")
                    || r.skills.as_ref().is_none_or(|s| s.contains(&it.name))
            }
            _ => true,
        };
        if !managed {
            it.status = "unmanaged".into();
        }
    }
}

pub fn run(ctx: &Ctx, input: &CheckInput) -> Result<CheckReport> {
    let lookup = |k: &str| ctx.lookup(k);
    let resolved = input
        .manifest
        .map(|m| m.resolve(input.host, input.project, &ctx.paths.home));
    let project_path = match &resolved {
        Some(r) => r.project.as_ref().map(|p| p.path.clone()),
        None => input.project.map(canonical),
    };
    let live = LiveConfig::load(&ctx.paths, project_path.as_deref())?;
    let inv = scan::scan(&live, &ctx.paths);
    let fingerprint = inv.fingerprint();
    let mut items = inv.items;
    let mut warnings = Vec::new();
    let mut drifts = Vec::new();
    let mut secret_errors = Vec::new();

    // Health: every live server, plus manifest servers not yet installed.
    let mut servers: Vec<(String, crate::manifest::McpSpec)> = inv
        .servers
        .iter()
        .map(|s| (s.name.clone(), s.spec.clone()))
        .collect();
    if let Some(r) = &resolved {
        let project_mcp = r.project.iter().flat_map(|p| p.layer.mcp.iter());
        for (name, entry) in r.user.mcp.iter().chain(project_mcp) {
            if let McpEntry::Spec(spec) = entry
                && !servers.iter().any(|(n, _)| n == name)
            {
                servers.push((name.clone(), spec.clone()));
            }
        }
    }
    let path_var = ctx.path_var();
    let mcp_health: Vec<McpHealth> = servers
        .iter()
        .map(|(n, s)| health::check(n, s, &path_var, &lookup))
        .collect();
    for h in &mcp_health {
        if let Some(it) = items
            .iter_mut()
            .find(|i| i.kind == "mcp" && i.name == h.name)
        {
            it.detail = format!("{}; {}", it.detail, h.detail);
            if h.status.is_broken() {
                it.status = "broken".into();
            }
        }
    }

    if let (Some(m), Some(r)) = (input.manifest, &resolved) {
        warnings.extend(r.warnings.iter().cloned());
        secret_errors = secrets::lint(m);
        mark_managed(&mut items, r);
        drifts = drift::compute(r, &live, &lookup)
            .iter()
            .map(|c| c.to_drift())
            .collect();
        for d in &drifts {
            let kind = item_kind(&d.kind);
            if let Some(it) = items
                .iter_mut()
                .find(|i| i.kind == kind && i.name == d.name)
            {
                it.status = "drift".into();
            }
        }
    }
    for it in items.iter().filter(|i| i.status == "not_installed") {
        warnings.push(format!(
            "plugin {} is enabled in settings but not installed",
            it.name
        ));
    }

    let static_total: u64 = items.iter().map(|i| i.always_on_tokens).sum();
    let mut estimated = static_total;
    match ProbeCache::load(&ctx.paths.probes_cache()) {
        Ok(cache) => {
            if let Some(p) = cache.entries.get(&fingerprint) {
                let (tokens, note) = match p.delta_tokens {
                    Some(d) => {
                        estimated = d.max(0) as u64;
                        (
                            estimated,
                            format!("delta vs baseline {}", p.baseline_tokens.unwrap_or(0)),
                        )
                    }
                    None => (
                        p.turn1_prefix_tokens,
                        "no baseline; budget uses static estimate".into(),
                    ),
                };
                items.push(Item {
                    provider: "claude",
                    kind: "probe".into(),
                    name: "turn1_prefix".into(),
                    always_on_tokens: tokens,
                    source: Source::Probed,
                    confidence: Confidence::High,
                    status: "ok".into(),
                    detail: format!(
                        "{} prefix tokens via {} at {}; {note}",
                        p.turn1_prefix_tokens, p.model, p.probed_at
                    ),
                    component: None,
                });
            }
        }
        Err(e) => warnings.push(format!("ignoring probe cache: {e:#}")),
    }

    let budget = resolved.as_ref().map(|r| r.budget).unwrap_or_default();
    let broken = mcp_health.iter().any(|h| h.status.is_broken());
    let status = if broken || !secret_errors.is_empty() {
        Status::Error
    } else if !drifts.is_empty() {
        Status::Drift
    } else if budget
        .max_always_on_tokens
        .is_some_and(|max| estimated > max)
    {
        Status::OverBudget
    } else if budget.warn_always_on_tokens.is_some_and(|w| estimated > w) || !warnings.is_empty() {
        Status::Warn
    } else {
        Status::Ok
    };

    Ok(CheckReport {
        schema_version: SCHEMA_VERSION,
        host: input.host.map(str::to_owned),
        project: project_path.map(|p| p.display().to_string()),
        budget_tokens: budget.max_always_on_tokens,
        warn_tokens: budget.warn_always_on_tokens,
        estimated_always_on_tokens: estimated,
        status,
        fingerprint,
        items,
        drifts,
        mcp_health,
        secret_errors,
        warnings,
    })
}

pub fn render_text(r: &CheckReport) -> String {
    let mut s = String::new();
    let budget = r
        .budget_tokens
        .map_or("none".to_string(), |b| b.to_string());
    let _ = writeln!(
        s,
        "loadout check: {}  (always-on ≈ {} tokens, budget {budget})",
        r.status.as_str().to_uppercase(),
        r.estimated_always_on_tokens
    );
    if let Some(h) = &r.host {
        let _ = writeln!(s, "host: {h}");
    }
    if let Some(p) = &r.project {
        let _ = writeln!(s, "project: {p}");
    }
    let _ = writeln!(s, "\nITEMS");
    for i in &r.items {
        let _ = writeln!(
            s,
            "  {:<20} {:<45} {:>7}  {:<11} {}",
            i.kind, i.name, i.always_on_tokens, i.status, i.detail
        );
    }
    if !r.mcp_health.is_empty() {
        let _ = writeln!(s, "\nMCP HEALTH");
        for h in &r.mcp_health {
            let status = serde_json::to_value(h.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let _ = writeln!(s, "  {:<28} {:<15} {}", h.name, status, h.detail);
        }
    }
    let sections: [(&str, Vec<String>); 3] = [
        (
            "DRIFT",
            r.drifts
                .iter()
                .map(|d| {
                    format!(
                        "{} {} [{}]: expected {}, actual {}",
                        d.kind, d.name, d.scope, d.expected, d.actual
                    )
                })
                .collect(),
        ),
        (
            "SECRET ERRORS",
            r.secret_errors
                .iter()
                .map(|e| format!("{}.{}: {}", e.path, e.key, e.message))
                .collect(),
        ),
        ("WARNINGS", r.warnings.clone()),
    ];
    for (title, lines) in sections {
        if !lines.is_empty() {
            let _ = writeln!(s, "\n{title}");
            for l in lines {
                let _ = writeln!(s, "  {l}");
            }
        }
    }
    s
}
