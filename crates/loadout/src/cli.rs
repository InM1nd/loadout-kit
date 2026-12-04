use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use claude_core::ClaudePaths;
use claude_core::live::LiveConfig;

use crate::apply::{self, ApplyOptions};
use crate::check::{self, CheckInput};
use crate::ctx::Ctx;
use crate::import;
use crate::manifest::Manifest;
use crate::plan;
use crate::probe::{self, ProbeOptions};
use crate::runner::SystemRunner;

const DEFAULT_MANIFEST: &str = "loadout.toml";

#[derive(Parser, Debug)]
#[command(
    name = "loadout",
    version,
    about = "Declarative Claude Code loadout: budget, drift, MCP health, apply/revert"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone)]
pub struct Target {
    /// Manifest path [default: ./loadout.toml]
    #[arg(long)]
    pub manifest: Option<PathBuf>,
    /// Host profile: merges [host.<name>] onto [claude]
    #[arg(long, env = "LOADOUT_HOST")]
    pub host: Option<String>,
    /// Project path (or [project.<name>] section name)
    #[arg(long)]
    pub project: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Offline report: always-on token budget, drift, MCP health, secret lint
    Check {
        #[command(flatten)]
        target: Target,
        /// Machine-readable output (stable schema v1)
        #[arg(long)]
        json: bool,
    },
    /// Run one real Claude API turn to measure the prefix. Uses Claude usage and may start configured plugins, hooks, and MCP servers.
    Probe {
        #[arg(long)]
        manifest: Option<PathBuf>,
        #[arg(long, default_value = "haiku")]
        model: String,
        #[arg(long)]
        project: Option<PathBuf>,
        /// Baseline prefix tokens to compute the loadout delta against
        #[arg(long)]
        baseline: Option<u64>,
        /// Store this probe's prefix as the baseline for future deltas
        #[arg(long)]
        set_baseline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Propose a loadout.toml from the live config (read-only; never writes)
    Import {
        #[command(flatten)]
        target: Target,
        /// Print a unified diff against the existing manifest
        #[arg(long)]
        diff: bool,
    },
    /// Show the actions `apply` would run (manifest → machine)
    Plan {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        json: bool,
    },
    /// Apply the plan via the official `claude` CLI, with a backup
    Apply {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        dry_run: bool,
        /// Required to make changes
        #[arg(long)]
        yes: bool,
    },
    /// Undo an apply from its backup
    Revert {
        /// Backup id [default: latest not yet reverted]
        #[arg(long)]
        backup: Option<String>,
        /// List backups
        #[arg(long)]
        list: bool,
    },
}

fn manifest_path(arg: &Option<PathBuf>) -> (PathBuf, bool) {
    match arg {
        Some(p) => (p.clone(), true),
        None => (PathBuf::from(DEFAULT_MANIFEST), false),
    }
}

/// Explicit path must exist; the default may be absent.
fn load_optional(arg: &Option<PathBuf>) -> Result<Option<Manifest>> {
    let (path, explicit) = manifest_path(arg);
    if !explicit && !path.exists() {
        return Ok(None);
    }
    Manifest::load(&path).map(Some)
}

fn load_required(arg: &Option<PathBuf>) -> Result<Manifest> {
    let (path, _) = manifest_path(arg);
    if !path.exists() {
        bail!(
            "manifest {} not found; create one with `loadout import > {DEFAULT_MANIFEST}`",
            path.display()
        );
    }
    Manifest::load(&path)
}

fn json_line(out: &mut dyn Write, v: &impl serde::Serialize) -> Result<()> {
    writeln!(out, "{}", serde_json::to_string_pretty(v)?)?;
    Ok(())
}

pub fn run(cli: Cli, ctx: &Ctx, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32> {
    if let Some(dir) = ctx
        .lookup("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
    {
        let configured = PathBuf::from(dir);
        let matches_default = configured == ctx.paths.claude_dir
            || matches!(
                (configured.canonicalize(), ctx.paths.claude_dir.canonicalize()),
                (Ok(configured), Ok(default)) if configured == default
            );
        if !matches_default {
            bail!(
                "loadout uses the default Claude profile; a custom CLAUDE_CONFIG_DIR is unsupported"
            );
        }
    }
    match cli.command {
        Command::Check { target, json } => {
            let manifest = load_optional(&target.manifest)?;
            let report = check::run(
                ctx,
                &CheckInput {
                    manifest: manifest.as_ref(),
                    host: target.host.as_deref(),
                    project: target.project.as_deref(),
                },
            )?;
            if json {
                json_line(out, &report)?;
            } else {
                write!(out, "{}", check::render_text(&report))?;
            }
            Ok(report.status.exit_code())
        }
        Command::Probe {
            manifest,
            model,
            project,
            baseline,
            set_baseline,
            json,
        } => {
            let manifest = load_optional(&manifest)?;
            let project = match (&manifest, project) {
                (Some(m), Some(p)) => m
                    .resolve(None, Some(&p), &ctx.paths.home)
                    .project
                    .map(|p| p.path),
                (None, Some(p)) => Some(std::fs::canonicalize(&p).unwrap_or(p)),
                (_, None) => None,
            };
            let r = probe::run(
                ctx,
                &ProbeOptions {
                    model: &model,
                    project: project.as_deref(),
                    baseline,
                    set_baseline,
                },
            )?;
            if json {
                json_line(out, &r)?;
            } else {
                writeln!(
                    out,
                    "turn-1 prefix: {} tokens ({})",
                    r.turn1_prefix_tokens, r.model
                )?;
                match (r.baseline_tokens, r.delta_tokens) {
                    (Some(b), Some(d)) => {
                        writeln!(out, "baseline: {b}  delta (loadout cost): {d:+}")?
                    }
                    _ => writeln!(out, "no baseline (pass --baseline N or --set-baseline)")?,
                }
                writeln!(out, "plugins: {}", r.plugins.join(", "))?;
                writeln!(out, "skills: {}", r.skills.len())?;
                for s in &r.mcp_servers {
                    writeln!(out, "mcp {}: {}", s.name, s.status)?;
                }
                writeln!(out, "cached as {}", r.fingerprint)?;
            }
            Ok(0)
        }
        Command::Import { target, diff } => {
            let r = import::build(ctx, target.host.as_deref(), target.project.as_deref())?;
            for x in &r.redactions {
                writeln!(
                    err,
                    "warning: redacted literal secret mcp.{}.{}.{} -> ${{{}}}",
                    x.server, x.field, x.key, x.var
                )?;
            }
            for w in &r.warnings {
                writeln!(err, "warning: {w}")?;
            }
            let (path, _) = manifest_path(&target.manifest);
            if path.exists() {
                let current = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                if !Manifest::parse(&current)
                    .is_ok_and(|manifest| crate::secrets::lint(&manifest).is_empty())
                {
                    writeln!(
                        err,
                        "warning: existing manifest is invalid or contains possible secrets; printing the full proposal without a diff"
                    )?;
                    write!(out, "{}", r.toml)?;
                    return Ok(0);
                }
                let d = import::diff(&current, &r.toml, &path.display().to_string());
                if d.is_empty() {
                    writeln!(err, "{} already matches the live config", path.display())?;
                }
                write!(out, "{d}")?;
            } else {
                if diff {
                    writeln!(
                        err,
                        "note: {} does not exist; printing the full proposal",
                        path.display()
                    )?;
                }
                write!(out, "{}", r.toml)?;
            }
            Ok(0)
        }
        Command::Plan { target, json } => {
            let m = load_required(&target.manifest)?;
            apply::require_clean_manifest(&m)?;
            let r = m.resolve(
                target.host.as_deref(),
                target.project.as_deref(),
                &ctx.paths.home,
            );
            let live = LiveConfig::load(&ctx.paths, r.project.as_ref().map(|p| p.path.as_path()))?;
            let p = plan::build(&r, &live, &ctx.paths, &|k| ctx.lookup(k));
            if json {
                json_line(out, &p)?;
            } else {
                write!(out, "{}", plan::render_text(&p))?;
            }
            Ok(0)
        }
        Command::Apply {
            target,
            dry_run,
            yes,
        } => {
            let m = load_required(&target.manifest)?;
            let r = m.resolve(
                target.host.as_deref(),
                target.project.as_deref(),
                &ctx.paths.home,
            );
            apply::apply(ctx, &m, &r, &ApplyOptions { dry_run, yes }, out)?;
            Ok(0)
        }
        Command::Revert { backup, list } => {
            if list {
                let backups = apply::list_backups(&ctx.paths)?;
                if backups.is_empty() {
                    writeln!(out, "no backups")?;
                }
                for b in backups {
                    writeln!(
                        out,
                        "{}  {:<11} {} action(s)  created {}",
                        b.id,
                        b.status,
                        b.executed.len(),
                        b.created_at
                    )?;
                }
                return Ok(0);
            }
            apply::revert(ctx, backup.as_deref(), out)?;
            Ok(0)
        }
    }
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = (|| -> Result<i32> {
        let runner = SystemRunner;
        let ctx = Ctx {
            paths: ClaudePaths::discover()?,
            runner: &runner,
            env: std::env::vars().collect(),
        };
        run(
            cli,
            &ctx,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )
    })();
    match result {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}
