//! Usage parser for Claude Code JSONL transcripts and `--output-format
//! stream-json` output. Both carry `{"type":"assistant","message":{id,usage}}`
//! events; stream-json additionally ends with a `{"type":"result"}` event.

use std::collections::HashSet;
use std::io::BufRead;

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCounts {
    pub input: u64,
    pub cache_creation: u64,
    pub cache_creation_5m: u64,
    pub cache_creation_1h: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl TokenCounts {
    /// Prompt prefix size: everything the model read before generating.
    pub fn prefix(&self) -> u64 {
        self.input + self.cache_creation + self.cache_read
    }

    pub fn add(&mut self, o: &TokenCounts) {
        self.input += o.input;
        self.cache_creation += o.cache_creation;
        self.cache_creation_5m += o.cache_creation_5m;
        self.cache_creation_1h += o.cache_creation_1h;
        self.cache_read += o.cache_read;
        self.output += o.output;
    }

    /// Parse an Anthropic `usage` object.
    pub fn from_usage(u: &Value) -> Self {
        let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let cache_creation = n(u, "cache_creation_input_tokens");
        let (m5, h1) = match u.get("cache_creation") {
            Some(cc) if cc.is_object() => (
                n(cc, "ephemeral_5m_input_tokens"),
                n(cc, "ephemeral_1h_input_tokens"),
            ),
            // No TTL breakdown: the API default TTL is 5 minutes.
            _ => (cache_creation, 0),
        };
        Self {
            input: n(u, "input_tokens"),
            cache_creation,
            cache_creation_5m: m5,
            cache_creation_1h: h1,
            cache_read: n(u, "cache_read_input_tokens"),
            output: n(u, "output_tokens"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageUsage {
    pub id: Option<String>,
    pub model: Option<String>,
    /// Top-level `usage` as reported.
    pub usage: TokenCounts,
    /// Sum of executor iterations (`type != "advisor_message"`), or the
    /// top-level usage when no `iterations[]` are present.
    pub executor: TokenCounts,
    /// Sum of `advisor_message` iterations.
    pub advisor: TokenCounts,
    pub iterations: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultEvent {
    pub usage: Option<TokenCounts>,
    pub total_cost_usd: Option<f64>,
    pub num_turns: Option<u64>,
    pub is_error: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    pub messages: Vec<MessageUsage>,
    pub totals: TokenCounts,
    pub executor_totals: TokenCounts,
    pub advisor_totals: TokenCounts,
    pub duplicates_skipped: usize,
    pub malformed_lines: usize,
    pub result: Option<ResultEvent>,
}

impl UsageReport {
    /// Turn-1 prefix: `input + cache_creation + cache_read` of the first
    /// (deduplicated) assistant message — the always-on context size.
    pub fn turn1_prefix_tokens(&self) -> Option<u64> {
        self.messages.first().map(|m| m.usage.prefix())
    }
}

fn message_usage(msg: &Value) -> Option<MessageUsage> {
    let u = msg.get("usage")?;
    let usage = TokenCounts::from_usage(u);
    let mut executor = TokenCounts::default();
    let mut advisor = TokenCounts::default();
    let iterations = u.get("iterations").and_then(Value::as_array);
    match iterations {
        Some(its) if !its.is_empty() => {
            for it in its {
                let c = TokenCounts::from_usage(it);
                if it.get("type").and_then(Value::as_str) == Some("advisor_message") {
                    advisor.add(&c);
                } else {
                    executor.add(&c);
                }
            }
        }
        _ => executor = usage,
    }
    Some(MessageUsage {
        id: msg.get("id").and_then(Value::as_str).map(str::to_owned),
        model: msg.get("model").and_then(Value::as_str).map(str::to_owned),
        usage,
        executor,
        advisor,
        iterations: iterations.map_or(0, Vec::len),
    })
}

/// Parse JSONL from any reader. Assistant messages are deduplicated by
/// `message.id` (Claude Code writes one line per content block, each repeating
/// the same usage). Malformed lines are counted, not fatal.
pub fn parse_reader<R: BufRead>(reader: R) -> Result<UsageReport> {
    let mut report = UsageReport::default();
    let mut seen = HashSet::new();
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            report.malformed_lines += 1;
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(m) = event.get("message").and_then(message_usage) else {
                    continue;
                };
                if let Some(id) = &m.id
                    && !seen.insert(id.clone())
                {
                    report.duplicates_skipped += 1;
                    continue;
                }
                report.totals.add(&m.usage);
                report.executor_totals.add(&m.executor);
                report.advisor_totals.add(&m.advisor);
                report.messages.push(m);
            }
            Some("result") => {
                report.result = Some(ResultEvent {
                    usage: event.get("usage").map(TokenCounts::from_usage),
                    total_cost_usd: event.get("total_cost_usd").and_then(Value::as_f64),
                    num_turns: event.get("num_turns").and_then(Value::as_u64),
                    is_error: event
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
            _ => {}
        }
    }
    Ok(report)
}

pub fn parse_str(s: &str) -> Result<UsageReport> {
    parse_reader(s.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE_A: &str = r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":300,"cache_read_input_tokens":1000,"output_tokens":50,"cache_creation":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":200}}}}"#;

    #[test]
    fn dedups_by_message_id_and_sums_prefix() {
        let second = r#"{"type":"assistant","message":{"id":"msg_2","usage":{"input_tokens":5,"cache_creation_input_tokens":10,"cache_read_input_tokens":1302,"output_tokens":7}}}"#;
        let input = format!("{LINE_A}\n{LINE_A}\n{second}\nnot json\n");
        let r = parse_str(&input).unwrap();
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.duplicates_skipped, 1);
        assert_eq!(r.malformed_lines, 1);
        assert_eq!(r.turn1_prefix_tokens(), Some(2 + 300 + 1000));
        assert_eq!(r.totals.output, 57);
        assert_eq!(r.totals.input, 7);
    }

    #[test]
    fn cache_creation_ttl_buckets() {
        let r = parse_str(LINE_A).unwrap();
        assert_eq!(r.totals.cache_creation_5m, 100);
        assert_eq!(r.totals.cache_creation_1h, 200);
        // Missing breakdown falls back to the 5m default TTL.
        let r = parse_str(r#"{"type":"assistant","message":{"id":"x","usage":{"cache_creation_input_tokens":42}}}"#).unwrap();
        assert_eq!(r.totals.cache_creation_5m, 42);
        assert_eq!(r.totals.cache_creation_1h, 0);
    }

    #[test]
    fn splits_advisor_and_executor_iterations() {
        let line = r#"{"type":"assistant","message":{"id":"m","usage":{"input_tokens":10,"output_tokens":20,"iterations":[
            {"type":"message","input_tokens":4,"output_tokens":5,"cache_read_input_tokens":100},
            {"type":"advisor_message","input_tokens":6,"output_tokens":15,"cache_creation_input_tokens":8,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":8}},
            {"type":"message","input_tokens":1,"output_tokens":1}
        ]}}}"#
            .replace('\n', "");
        let r = parse_str(&line).unwrap();
        let m = &r.messages[0];
        assert_eq!(m.iterations, 3);
        assert_eq!(m.executor.input, 5);
        assert_eq!(m.executor.output, 6);
        assert_eq!(m.executor.cache_read, 100);
        assert_eq!(m.advisor.input, 6);
        assert_eq!(m.advisor.output, 15);
        assert_eq!(m.advisor.cache_creation_1h, 8);
        assert_eq!(r.advisor_totals.output, 15);
        assert_eq!(m.usage.input, 10);
    }

    #[test]
    fn no_iterations_means_executor_equals_usage() {
        let r = parse_str(LINE_A).unwrap();
        assert_eq!(r.messages[0].executor, r.messages[0].usage);
        assert_eq!(r.advisor_totals, TokenCounts::default());
    }

    #[test]
    fn parses_stream_json_result() {
        let s = format!(
            "{}\n{LINE_A}\n{}\n",
            r#"{"type":"system","subtype":"init","plugins":[]}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"total_cost_usd":0.0123,"usage":{"input_tokens":3,"output_tokens":4}}"#
        );
        let r = parse_str(&s).unwrap();
        let res = r.result.clone().unwrap();
        assert_eq!(res.num_turns, Some(1));
        assert_eq!(res.total_cost_usd, Some(0.0123));
        assert_eq!(res.usage.unwrap().output, 4);
        assert_eq!(r.turn1_prefix_tokens(), Some(1302));
    }
}
