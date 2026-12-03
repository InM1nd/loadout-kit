use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use claude_core::ClaudePaths;
use claude_core::rates::{self, Rates};
use claude_core::time;
use claude_core::transcript::{self, SessionFiles};

use crate::analyze::{self, Options};
use crate::render;

const DEFAULT_SINCE: &str = "7d";

#[derive(Parser, Debug)]
#[command(
    name = "cost-forensics",
    version,
    about = "Where did my Claude Code money go? Cache cliffs, advisor share, prefix tax, tier jumps"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Analyze one transcript, a project directory, or every recent session
    Analyze {
        /// Transcript `.jsonl`, project directory or projects root
        /// [default: ~/.claude/projects, sessions active in the last 7 days]
        #[arg(long)]
        path: Option<PathBuf>,
        /// Only sessions active since `7d`, `12h`, `30` (days) or a date
        /// (`2026-12-01`, RFC 3339)
        #[arg(long)]
        since: Option<String>,
        /// LiteLLM model_prices JSON (or Tandem's rates cache)
        #[arg(long)]
        rates: Option<PathBuf>,
        /// Machine-readable output (stable schema v1)
        #[arg(long)]
        json: bool,
        /// Evidence rows per cause
        #[arg(long, default_value_t = 5)]
        top: usize,
    },
    /// Deep single-session breakdown with a per-turn table
    Session {
        /// Main session transcript `.jsonl` (subagents are found next to it)
        path: PathBuf,
        #[arg(long)]
        rates: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
}

/// `7d`, `12h`, `30` (days) or an absolute date → Unix ms.
pub fn parse_since(s: &str, now_ms: i64) -> Result<i64> {
    let s = s.trim();
    let rel = |n: &str, unit: i64| n.parse::<i64>().ok().map(|n| now_ms - n * unit);
    let day = 86_400_000;
    s.strip_suffix('d')
        .and_then(|n| rel(n, day))
        .or_else(|| s.strip_suffix('h').and_then(|n| rel(n, 3_600_000)))
        .or_else(|| rel(s, day))
        .or_else(|| time::parse_ms(s))
        .with_context(|| format!("invalid --since {s:?} (use 7d, 12h, 30 or 2026-12-01)"))
}

/// `--rates`, else Tandem's cached LiteLLM snapshot, else none (token-only).
fn resolve_rates(
    arg: Option<&Path>,
    home: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<Rates>> {
    if let Some(p) = arg {
        return Rates::load(p).map(Some);
    }
    for p in rates::tandem_cache_candidates(home) {
        match Rates::load(&p) {
            Ok(r) => return Ok(Some(r)),
            Err(e) => warnings.push(format!("ignoring rates cache {}: {e:#}", p.display())),
        }
    }
    Ok(None)
}

fn run(cli: Cli) -> Result<()> {
    let paths = ClaudePaths::discover()?;
    let now_ms = time::unix_ms(SystemTime::now());
    let mut warnings = Vec::new();
    let (files, rates_arg, json, opts) = match &cli.command {
        Command::Analyze {
            path,
            since,
            rates,
            json,
            top,
        } => {
            let files = match path {
                Some(p) => {
                    let since = since
                        .as_deref()
                        .map(|s| parse_since(s, now_ms))
                        .transpose()?;
                    transcript::discover_path(p, since)?
                }
                None => {
                    let since = parse_since(since.as_deref().unwrap_or(DEFAULT_SINCE), now_ms)?;
                    transcript::discover(&paths.projects_dir, Some(since))
                }
            };
            let opts = Options {
                top: *top,
                ..Options::default()
            };
            (files, rates.clone(), *json, opts)
        }
        Command::Session {
            path,
            rates,
            json,
            top,
        } => {
            if !path.is_file() {
                bail!("{} is not a transcript file", path.display());
            }
            let opts = Options {
                top: *top,
                turns: true,
                ..Options::default()
            };
            (
                transcript::discover_path(path, None)?,
                rates.clone(),
                *json,
                opts,
            )
        }
    };
    let rates = resolve_rates(rates_arg.as_deref(), &paths.home, &mut warnings)?;
    let sessions = parse_all(&files, &mut warnings);
    let mut report = analyze::analyze(&sessions, rates.as_ref(), &opts);
    warnings.append(&mut report.warnings);
    report.warnings = warnings;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render::human(&report));
    }
    Ok(())
}

fn parse_all(files: &[SessionFiles], warnings: &mut Vec<String>) -> Vec<transcript::Session> {
    files
        .iter()
        .filter_map(|f| match transcript::parse_session(f) {
            Ok(s) => Some(s),
            Err(e) => {
                warnings.push(format!("skipping session {}: {e:#}", f.id));
                None
            }
        })
        .collect()
}

pub fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cost-forensics: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_forms() {
        let now = 10 * 86_400_000;
        assert_eq!(parse_since("7d", now).unwrap(), 3 * 86_400_000);
        assert_eq!(parse_since("7", now).unwrap(), 3 * 86_400_000);
        assert_eq!(parse_since("24h", now).unwrap(), 9 * 86_400_000);
        assert_eq!(parse_since("1970-01-02", now).unwrap(), 86_400_000);
        assert!(parse_since("soon", now).is_err());
    }
}
