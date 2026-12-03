//! Golden parity: per-turn cost of the sanitized fixture must match the
//! independent Python oracle (`fixtures/golden/reference.py`) to the microdollar.

use std::path::PathBuf;

use claude_core::pricing;
use claude_core::rates::Rates;
use claude_core::transcript::{self, Ttl};
use serde_json::Value;

fn golden() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/golden")
}

fn micro(x: f64) -> i64 {
    (x * 1e6).round() as i64
}

#[test]
fn per_turn_costs_match_oracle() {
    let g = golden();
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(g.join("expected.json")).unwrap()).unwrap();
    let rates = Rates::load(&g.join("rates.json")).unwrap();
    let files = transcript::discover_path(&g.join("transcript.jsonl"), None).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[0].subagents.len(),
        1,
        "subagent transcript discovered"
    );
    let session = transcript::parse_session(&files[0]).unwrap();
    assert_eq!(session.malformed_lines, 1);
    assert_eq!(session.duplicates_merged, 2, "streamed entries folded");

    let rows = expected["turns"].as_array().unwrap();
    let mut i = 0;
    let (mut exec, mut adv) = (0.0, 0.0);
    for (agent, turns) in session.chains() {
        for (n, t) in turns.iter().enumerate() {
            let want = &rows[i];
            assert_eq!(want["agent"].as_str(), agent, "row {i}");
            assert_eq!(want["turn"], n);
            let p = pricing::price_calls(rates.get(&t.model).unwrap(), t.executor_calls(), t.fast);
            let a: f64 = t
                .advisor
                .iter()
                .map(|c| {
                    let m = c.model.as_deref().unwrap_or(&t.model);
                    pricing::price(rates.get(m).unwrap(), &c.tokens, t.fast)
                        .cost
                        .total()
                })
                .sum();
            assert_eq!(
                micro(p.cost.total()),
                micro(want["costUsd"].as_f64().unwrap()),
                "row {i} cost"
            );
            assert_eq!(
                micro(a),
                micro(want["advisorCostUsd"].as_f64().unwrap()),
                "row {i} advisor"
            );
            assert_eq!(
                p.applied.tier_threshold,
                want["tierThresholdTokens"].as_u64(),
                "row {i} tier"
            );
            exec += p.cost.total();
            adv += a;
            i += 1;
        }
    }
    assert_eq!(i, rows.len());
    let s = &expected["summary"];
    assert_eq!(micro(exec), micro(s["executorCostUsd"].as_f64().unwrap()));
    assert_eq!(micro(adv), micro(s["advisorCostUsd"].as_f64().unwrap()));
}

#[test]
fn observed_ttls_per_thread() {
    let files = transcript::discover_path(&golden().join("transcript.jsonl"), None).unwrap();
    let s = transcript::parse_session(&files[0]).unwrap();
    let chains = s.chains();
    assert_eq!(
        chains[0].1[0].observed_ttl(),
        Some(Ttl::OneHour),
        "main writes 1h"
    );
    assert_eq!(
        chains[1].1[0].observed_ttl(),
        Some(Ttl::FiveMinutes),
        "subagent writes 5m"
    );
    // Legacy entry without a cache_creation breakdown defaults to 5m.
    assert_eq!(chains[1].1[3].observed_ttl(), Some(Ttl::FiveMinutes));
    assert_eq!(chains[0].1[2].advisor.len(), 1);
}
