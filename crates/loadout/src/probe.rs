//! `loadout probe`: run one tiny headless Claude turn and measure the real
//! Turn-1 prefix. Results are cached by component fingerprint so `check` can
//! use exact numbers while the loadout is unchanged.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use claude_core::live::LiveConfig;
use claude_core::{fsutil, time, usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ctx::Ctx;
use crate::runner::Cmd;
use crate::scan;

pub const PROMPT: &str = "Reply with just: ok";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeMcp {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub fingerprint: String,
    pub model: String,
    pub project: Option<String>,
    pub probed_at: String,
    pub turn1_prefix_tokens: u64,
    pub baseline_tokens: Option<u64>,
    /// `turn1_prefix_tokens - baseline_tokens`: what the loadout costs.
    pub delta_tokens: Option<i64>,
    pub plugins: Vec<String>,
    pub skills: Vec<String>,
    pub mcp_servers: Vec<ProbeMcp>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCache {
    #[serde(default)]
    pub baseline_tokens: Option<u64>,
    #[serde(default)]
    pub entries: BTreeMap<String, ProbeResult>,
}

impl ProbeCache {
    pub fn load(path: &Path) -> Result<Self> {
        match fsutil::read_json(path)? {
            Some(v) => serde_json::from_value(v)
                .with_context(|| format!("invalid probe cache {}", path.display())),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fsutil::write_json_atomic(path, &serde_json::to_value(self)?)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InitInfo {
    pub plugins: Vec<String>,
    pub skills: Vec<String>,
    pub mcp_servers: Vec<ProbeMcp>,
}

fn names(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().or_else(|| x.get("name").and_then(Value::as_str)))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Loaded components from the stream-json `system/init` event.
pub fn parse_init(stream: &str) -> InitInfo {
    let init = stream
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "system" && v["subtype"] == "init");
    let Some(init) = init else {
        return InitInfo::default();
    };
    InitInfo {
        plugins: names(init.get("plugins")),
        skills: names(init.get("skills")),
        mcp_servers: init
            .get("mcp_servers")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|s| {
                        Some(ProbeMcp {
                            name: s.get("name")?.as_str()?.to_owned(),
                            status: s
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub fn probe_cmd(model: &str) -> Vec<String> {
    [
        "-p",
        PROMPT,
        "--model",
        model,
        "--max-turns",
        "1",
        "--verbose",
        "--output-format",
        "stream-json",
        "--no-session-persistence",
    ]
    .map(str::to_owned)
    .to_vec()
}

pub struct ProbeOptions<'a> {
    pub model: &'a str,
    pub project: Option<&'a Path>,
    pub baseline: Option<u64>,
    pub set_baseline: bool,
}

pub fn run(ctx: &Ctx, opts: &ProbeOptions) -> Result<ProbeResult> {
    let live = LiveConfig::load(&ctx.paths, opts.project)?;
    let fingerprint = scan::scan(&live, &ctx.paths).fingerprint();

    let cmd = Cmd::claude(probe_cmd(opts.model)).cwd(opts.project.map(Path::to_path_buf));
    let out = ctx.runner.run(&cmd)?;
    if !out.success() {
        bail!(
            "`{}` failed (exit {}): {}",
            cmd.display(),
            out.code,
            out.stderr.trim()
        );
    }
    let report = usage::parse_str(&out.stdout)?;
    let Some(prefix) = report.turn1_prefix_tokens() else {
        bail!("no assistant usage in claude stream-json output");
    };
    let init = parse_init(&out.stdout);

    let cache_path = ctx.paths.probes_cache();
    let mut cache = ProbeCache::load(&cache_path)?;
    if opts.set_baseline {
        cache.baseline_tokens = Some(prefix);
    }
    let baseline = opts.baseline.or(cache.baseline_tokens);
    let result = ProbeResult {
        fingerprint: fingerprint.clone(),
        model: opts.model.to_owned(),
        project: opts.project.map(|p| p.display().to_string()),
        probed_at: time::now_rfc3339(),
        turn1_prefix_tokens: prefix,
        baseline_tokens: baseline,
        delta_tokens: baseline.map(|b| prefix as i64 - b as i64),
        plugins: init.plugins,
        skills: init.skills,
        mcp_servers: init.mcp_servers,
    };
    cache.entries.insert(fingerprint, result.clone());
    cache.save(&cache_path)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CmdOutput, MockRunner};

    const STREAM: &str = r#"{"type":"system","subtype":"init","plugins":[{"name":"caveman","path":"/x"}],"skills":["adapt","caveman:caveman"],"mcp_servers":[{"name":"visual-qa","status":"connected"},{"name":"bad","status":"failed"}]}
{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":3,"cache_creation_input_tokens":12000,"cache_read_input_tokens":8000,"output_tokens":2}}}
{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":3,"cache_creation_input_tokens":12000,"cache_read_input_tokens":8000,"output_tokens":2}}}
{"type":"result","subtype":"success","is_error":false,"num_turns":1,"usage":{"input_tokens":3,"output_tokens":2}}
"#;

    #[test]
    fn parses_init_components() {
        let i = parse_init(STREAM);
        assert_eq!(i.plugins, vec!["caveman"]);
        assert_eq!(i.skills, vec!["adapt", "caveman:caveman"]);
        assert_eq!(
            i.mcp_servers[1],
            ProbeMcp {
                name: "bad".into(),
                status: "failed".into()
            }
        );
    }

    #[test]
    fn probe_runs_claude_and_caches() {
        let home = tempfile::tempdir().unwrap();
        let runner = MockRunner::with_replies([CmdOutput::ok(STREAM), CmdOutput::ok(STREAM)]);
        let ctx = Ctx {
            paths: claude_core::ClaudePaths::from_home(home.path()),
            runner: &runner,
            env: Default::default(),
        };
        let r = run(
            &ctx,
            &ProbeOptions {
                model: "haiku",
                project: None,
                baseline: Some(15000),
                set_baseline: false,
            },
        )
        .unwrap();
        assert_eq!(r.turn1_prefix_tokens, 20003);
        assert_eq!(r.delta_tokens, Some(5003));
        assert_eq!(
            runner.commands()[0],
            "claude -p Reply with just: ok --model haiku --max-turns 1 --verbose --output-format stream-json --no-session-persistence"
        );
        let cache = ProbeCache::load(&ctx.paths.probes_cache()).unwrap();
        assert_eq!(cache.entries[&r.fingerprint].turn1_prefix_tokens, 20003);

        // --set-baseline stores this run as the baseline for later deltas.
        let r = run(
            &ctx,
            &ProbeOptions {
                model: "haiku",
                project: None,
                baseline: None,
                set_baseline: true,
            },
        )
        .unwrap();
        assert_eq!(r.delta_tokens, Some(0));
        assert_eq!(
            ProbeCache::load(&ctx.paths.probes_cache())
                .unwrap()
                .baseline_tokens,
            Some(20003)
        );
    }

    #[test]
    fn probe_failure_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let runner = MockRunner::with_replies([CmdOutput {
            code: 1,
            stdout: String::new(),
            stderr: "boom".into(),
        }]);
        let ctx = Ctx {
            paths: claude_core::ClaudePaths::from_home(home.path()),
            runner: &runner,
            env: Default::default(),
        };
        let err = run(
            &ctx,
            &ProbeOptions {
                model: "haiku",
                project: None,
                baseline: None,
                set_baseline: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("boom"));
    }
}
