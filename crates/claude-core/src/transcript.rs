//! Full Claude Code session parser: discovers a session's main JSONL and its
//! subagent transcripts, deduplicates streamed assistant entries and yields
//! one [`Turn`] per API request with timestamps and observed cache TTLs.
//!
//! Layout under `~/.claude/projects/`:
//!
//! ```text
//! <project>/<session>.jsonl                      main thread
//! <project>/<session>/subagents/agent-<id>.jsonl subagent threads
//! ```

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::time;
use crate::usage::TokenCounts;

/// Claude Code's placeholder for local messages that never reached the API.
pub const SYNTHETIC_MODEL: &str = "<synthetic>";

#[derive(Debug, Clone, PartialEq)]
pub struct AdvisorCall {
    /// The advisor's own model (billed at its rates); `None` falls back to
    /// the executor model.
    pub model: Option<String>,
    pub tokens: TokenCounts,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// `message.id:requestId` dedupe key.
    pub key: String,
    pub model: String,
    /// `None` for the main thread, else the subagent id.
    pub agent_id: Option<String>,
    /// First and last streamed entry of this message (Unix ms).
    pub first_ms: i64,
    pub last_ms: i64,
    /// Executor tokens: the top-level `usage` (every executor call summed).
    pub usage: TokenCounts,
    /// `usage.iterations[]` entries with `type == "message"`: one per executor
    /// API call. Empty for legacy transcripts without `iterations[]`.
    pub executor_iterations: Vec<TokenCounts>,
    /// `usage.speed == "fast"`.
    pub fast: bool,
    /// `usage.iterations[]` entries with `type == "advisor_message"`.
    pub advisor: Vec<AdvisorCall>,
}

impl Turn {
    /// Executor API calls to price and measure one by one: the iterations,
    /// or the top-level `usage` when there are none.
    pub fn executor_calls(&self) -> &[TokenCounts] {
        if self.executor_iterations.is_empty() {
            std::slice::from_ref(&self.usage)
        } else {
            &self.executor_iterations
        }
    }

    /// Prompt size of the largest single executor call. The top-level
    /// `usage` sums every call, so its prefix overstates the context.
    pub fn context(&self) -> u64 {
        self.usage.context(&self.executor_iterations)
    }

    /// TTL the request wrote its cache with, if it wrote any.
    pub fn observed_ttl(&self) -> Option<Ttl> {
        if self.usage.cache_creation_1h > 0 {
            Some(Ttl::OneHour)
        } else if self.usage.cache_creation > 0 {
            Some(Ttl::FiveMinutes)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Ttl {
    FiveMinutes,
    OneHour,
}

impl Ttl {
    pub fn ms(self) -> i64 {
        match self {
            Ttl::FiveMinutes => 5 * 60_000,
            Ttl::OneHour => 60 * 60_000,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Ttl::FiveMinutes => "5m",
            Ttl::OneHour => "1h",
        }
    }
}

/// The files that make up one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFiles {
    pub id: String,
    /// Project directory name (Claude's path-encoded cwd).
    pub project: String,
    pub main: Option<PathBuf>,
    pub subagents: Vec<PathBuf>,
}

impl SessionFiles {
    pub fn all(&self) -> impl Iterator<Item = &PathBuf> {
        self.main.iter().chain(&self.subagents)
    }

    /// Newest mtime across the session's files (Unix ms).
    pub fn modified_ms(&self) -> i64 {
        self.all()
            .filter_map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
            .map(time::unix_ms)
            .max()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub id: String,
    pub project: String,
    /// Deduplicated turns sorted by `first_ms`.
    pub turns: Vec<Turn>,
    /// Streamed entries folded into an existing turn.
    pub duplicates_merged: usize,
    pub malformed_lines: usize,
}

impl Session {
    /// Turns grouped per thread (each thread has its own cache prefix),
    /// main thread first, then subagents by id.
    pub fn chains(&self) -> Vec<(Option<&str>, Vec<&Turn>)> {
        let mut out: Vec<(Option<&str>, Vec<&Turn>)> = Vec::new();
        for t in &self.turns {
            let id = t.agent_id.as_deref();
            match out.iter_mut().find(|(a, _)| *a == id) {
                Some((_, v)) => v.push(t),
                None => out.push((id, vec![t])),
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

fn jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    v.sort();
    v
}

fn name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn stem(p: &Path) -> String {
    p.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Sessions in one project directory, active at or after `since_ms`.
pub fn scan_project(dir: &Path, since_ms: Option<i64>) -> Vec<SessionFiles> {
    let project = name(dir);
    let mut out: Vec<SessionFiles> = jsonl_files(dir)
        .into_iter()
        .map(|f| SessionFiles {
            id: stem(&f),
            project: project.clone(),
            main: Some(f),
            subagents: Vec::new(),
        })
        .collect();
    // Subagent dirs, including ones whose main transcript is gone.
    for sub in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = sub.path();
        let agents = jsonl_files(&p.join("subagents"));
        if !p.is_dir() || agents.is_empty() {
            continue;
        }
        let id = name(&p);
        match out.iter_mut().find(|s| s.id == id) {
            Some(s) => s.subagents = agents,
            None => out.push(SessionFiles {
                id,
                project: project.clone(),
                main: None,
                subagents: agents,
            }),
        }
    }
    out.retain(|s| since_ms.is_none_or(|t| s.modified_ms() >= t));
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Every session under a projects root (`~/.claude/projects`).
pub fn discover(projects_dir: &Path, since_ms: Option<i64>) -> Vec<SessionFiles> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(projects_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.iter()
        .flat_map(|d| scan_project(d, since_ms))
        .collect()
}

/// Sessions for a user-supplied path: a transcript file (plus its subagents),
/// a project directory, or a projects root.
pub fn discover_path(path: &Path, since_ms: Option<i64>) -> Result<Vec<SessionFiles>> {
    let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.is_file() {
        let parent = path.parent().unwrap_or(Path::new(""));
        if name(parent) == "subagents" {
            // A lone subagent transcript.
            let session = parent.parent().unwrap_or(Path::new(""));
            return Ok(vec![SessionFiles {
                id: format!("{}/{}", name(session), stem(path)),
                project: session.parent().map(name).unwrap_or_default(),
                main: None,
                subagents: vec![path.to_path_buf()],
            }]);
        }
        return Ok(vec![SessionFiles {
            id: stem(path),
            project: name(parent),
            main: Some(path.to_path_buf()),
            subagents: jsonl_files(&parent.join(stem(path)).join("subagents")),
        }]);
    }
    let is_project = !jsonl_files(path).is_empty()
        || fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().join("subagents").is_dir());
    Ok(if is_project {
        scan_project(path, since_ms)
    } else {
        discover(path, since_ms)
    })
}

fn max_counts(a: &mut TokenCounts, b: &TokenCounts) {
    a.input = a.input.max(b.input);
    a.cache_creation = a.cache_creation.max(b.cache_creation);
    a.cache_creation_5m = a.cache_creation_5m.max(b.cache_creation_5m);
    a.cache_creation_1h = a.cache_creation_1h.max(b.cache_creation_1h);
    a.cache_read = a.cache_read.max(b.cache_read);
    a.output = a.output.max(b.output);
}

fn parse_turn(event: &Value, file_agent: Option<&str>) -> Option<Turn> {
    let msg = event.get("message")?;
    let usage = msg.get("usage").filter(|u| u.is_object())?;
    let ts = time::parse_ms(event.get("timestamp")?.as_str()?)?;
    let model = msg.get("model").and_then(Value::as_str).unwrap_or("");
    if model.is_empty() || model == SYNTHETIC_MODEL {
        return None;
    }
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let (id, req) = (s(msg, "id"), s(event, "requestId"));
    let key = match (&id, &req) {
        (None, None) => String::new(),
        _ => format!(
            "{}:{}",
            id.as_deref().unwrap_or(""),
            req.as_deref().unwrap_or("")
        ),
    };
    let sidechain = event.get("isSidechain").and_then(Value::as_bool) == Some(true);
    let agent_id = s(event, "agentId")
        .or_else(|| file_agent.map(str::to_owned))
        .or_else(|| sidechain.then(|| "sidechain".to_owned()));
    let advisor = usage
        .get("iterations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|it| it.get("type").and_then(Value::as_str) == Some("advisor_message"))
        .map(|it| AdvisorCall {
            model: s(it, "model").filter(|m| !m.is_empty() && m != SYNTHETIC_MODEL),
            tokens: TokenCounts::from_usage(it),
        })
        .collect();
    let (usage_counts, executor_iterations) = TokenCounts::from_usage_with_iterations(usage);
    Some(Turn {
        key,
        model: model.to_owned(),
        agent_id,
        first_ms: ts,
        last_ms: ts,
        usage: usage_counts,
        executor_iterations,
        fast: usage.get("speed").and_then(Value::as_str) == Some("fast"),
        advisor,
    })
}

/// Parse every file of a session. Streamed entries sharing a dedupe key are
/// folded into one turn using the maximum of each token channel (subagent
/// entries can progress from stream-start to final usage).
pub fn parse_session(files: &SessionFiles) -> Result<Session> {
    let mut session = Session {
        id: files.id.clone(),
        project: files.project.clone(),
        ..Session::default()
    };
    let mut index: HashMap<String, usize> = HashMap::new();
    for path in files.all() {
        let in_subagents = files.subagents.contains(path);
        let file_agent = in_subagents.then(|| {
            let s = stem(path);
            s.strip_prefix("agent-").unwrap_or(&s).to_owned()
        });
        let f = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        for line in BufReader::new(f).lines() {
            let line = line.with_context(|| format!("reading {}", path.display()))?;
            // Cheap pre-filter: only assistant entries carry usage.
            if !line.contains("\"assistant\"") {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                session.malformed_lines += 1;
                continue;
            };
            if event.get("type").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(turn) = parse_turn(&event, file_agent.as_deref()) else {
                continue;
            };
            if turn.key.is_empty() {
                session.turns.push(turn);
                continue;
            }
            match index.get(&turn.key) {
                Some(&i) => {
                    let held = &mut session.turns[i];
                    session.duplicates_merged += 1;
                    held.first_ms = held.first_ms.min(turn.first_ms);
                    held.last_ms = held.last_ms.max(turn.last_ms);
                    max_counts(&mut held.usage, &turn.usage);
                    for (j, it) in turn.executor_iterations.into_iter().enumerate() {
                        match held.executor_iterations.get_mut(j) {
                            Some(h) => max_counts(h, &it),
                            None => held.executor_iterations.push(it),
                        }
                    }
                    held.fast |= turn.fast;
                    for (j, call) in turn.advisor.into_iter().enumerate() {
                        match held.advisor.get_mut(j) {
                            Some(h) => {
                                max_counts(&mut h.tokens, &call.tokens);
                                h.model = h.model.take().or(call.model);
                            }
                            None => held.advisor.push(call),
                        }
                    }
                }
                None => {
                    index.insert(turn.key.clone(), session.turns.len());
                    session.turns.push(turn);
                }
            }
        }
    }
    session.turns.sort_by_key(|t| t.first_ms);
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, req: &str, ts: &str, usage: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","requestId":"{req}","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{usage}}}}}"#
        )
    }

    fn write(p: &Path, lines: &[String]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, lines.join("\n")).unwrap();
    }

    #[test]
    fn dedups_streamed_entries_with_channel_max() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("proj/s1.jsonl");
        write(
            &main,
            &[
                r#"{"type":"user","message":{"content":"hi"}}"#.into(),
                line("m1", "r1", "2026-12-03T10:00:00.000Z", r#"{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":100}}"#),
                line("m1", "r1", "2026-12-03T10:00:05.000Z", r#"{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":50,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":100}}"#),
                r#"{"type":"assistant", broken"#.into(),
                r#"{"type":"assistant","timestamp":"2026-12-03T10:00:06Z","message":{"id":"syn","model":"<synthetic>","usage":{"output_tokens":9}}}"#.into(),
                line("m2", "r2", "2026-12-03T10:01:00.000Z", r#"{"input_tokens":1,"cache_read_input_tokens":102,"output_tokens":3}"#),
            ],
        );
        let files = discover_path(&main, None).unwrap();
        assert_eq!(files.len(), 1);
        let s = parse_session(&files[0]).unwrap();
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.duplicates_merged, 1);
        assert_eq!(s.malformed_lines, 1);
        let t = &s.turns[0];
        assert_eq!(t.usage.output, 50, "final streamed usage wins");
        assert_eq!(t.last_ms - t.first_ms, 5_000);
        assert_eq!(t.observed_ttl(), Some(Ttl::OneHour));
        assert_eq!(s.turns[1].observed_ttl(), None);
        assert_eq!(t.agent_id, None);
    }

    #[test]
    fn discovers_subagents_and_filters_by_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("-home-me-code-x");
        write(
            &proj.join("s1.jsonl"),
            &[line(
                "m1",
                "r1",
                "2026-12-03T10:00:00Z",
                r#"{"output_tokens":1}"#,
            )],
        );
        write(
            &proj.join("s1/subagents/agent-abc.jsonl"),
            &[line(
                "m9",
                "r9",
                "2026-12-03T10:00:30Z",
                r#"{"output_tokens":2,"cache_creation_input_tokens":10}"#,
            )],
        );
        write(
            &proj.join("orphan/subagents/agent-zz.jsonl"),
            &[line(
                "m8",
                "r8",
                "2026-12-03T10:00:30Z",
                r#"{"output_tokens":2}"#,
            )],
        );
        let all = discover(dir.path(), None);
        assert_eq!(all.len(), 2);
        let s1 = all.iter().find(|s| s.id == "s1").unwrap();
        assert_eq!(s1.project, "-home-me-code-x");
        assert_eq!(s1.subagents.len(), 1);
        let s = parse_session(s1).unwrap();
        assert_eq!(s.turns.len(), 2);
        assert_eq!(s.turns[1].agent_id.as_deref(), Some("abc"));
        assert_eq!(s.turns[1].observed_ttl(), Some(Ttl::FiveMinutes));
        assert_eq!(s.chains().len(), 2);
        assert_eq!(s.chains()[0].0, None);
        // Project dir and root both resolve.
        assert_eq!(discover_path(&proj, None).unwrap().len(), 2);
        assert_eq!(discover_path(dir.path(), None).unwrap().len(), 2);
        assert!(discover(dir.path(), Some(i64::MAX)).is_empty());
        // A lone subagent file.
        let lone = discover_path(&proj.join("s1/subagents/agent-abc.jsonl"), None).unwrap();
        assert_eq!(lone[0].id, "s1/agent-abc");
        assert_eq!(lone[0].project, "-home-me-code-x");
    }

    #[test]
    fn multi_iteration_turn_keeps_per_call_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p/s.jsonl");
        let usage = crate::usage::tests::REAL_ADVISOR_USAGE;
        // Streamed twice: per-iteration channels fold by max like the top level.
        write(
            &p,
            &[
                line("m1", "r1", "2026-12-03T10:00:00Z", usage),
                line("m1", "r1", "2026-12-03T10:00:04Z", usage),
            ],
        );
        let s = parse_session(&discover_path(&p, None).unwrap()[0]).unwrap();
        assert_eq!(s.turns.len(), 1);
        let t = &s.turns[0];
        assert_eq!(t.executor_iterations.len(), 2);
        assert_eq!(t.executor_calls(), &t.executor_iterations[..]);
        assert_eq!(t.usage.cache_creation_1h, 4616);
        assert_eq!(t.usage.cache_creation_5m, 0);
        assert_eq!(t.usage.prefix(), 162_753, "roll-up sums both calls");
        assert_eq!(t.context(), 82_218, "one call's prompt, not the sum");
        assert_eq!(t.advisor.len(), 1);
        assert_eq!(t.advisor[0].tokens.input, 80_689);
    }

    #[test]
    fn extracts_advisor_iterations_and_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p/s.jsonl");
        write(
            &p,
            &[
                line(
                    "m1",
                    "r1",
                    "2026-12-03T10:00:00Z",
                    r#"{"input_tokens":5,"output_tokens":7,"speed":"fast","iterations":[{"type":"message","input_tokens":5,"output_tokens":7},{"type":"advisor_message","model":"claude-fable-5-2","input_tokens":3,"cache_read_input_tokens":900,"output_tokens":40}]}"#,
                ),
                line(
                    "m2",
                    "r2",
                    "2026-12-03T10:00:10Z",
                    r#"{"input_tokens":5,"output_tokens":7}"#,
                ),
            ],
        );
        let s = parse_session(&discover_path(&p, None).unwrap()[0]).unwrap();
        let t = &s.turns[0];
        assert!(t.fast);
        assert_eq!(t.usage.output, 7, "top-level usage is the executor's alone");
        assert_eq!(t.advisor.len(), 1);
        assert_eq!(t.advisor[0].model.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(t.advisor[0].tokens.cache_read, 900);
        assert!(s.turns[1].advisor.is_empty());
        assert!(s.turns[1].executor_iterations.is_empty());
        assert_eq!(s.turns[1].executor_calls(), &[s.turns[1].usage]);
        assert_eq!(s.turns[1].context(), s.turns[1].usage.prefix());
    }
}
