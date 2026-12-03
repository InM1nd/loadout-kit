//! Golden parity for detectors and counterfactuals, plus end-to-end CLI runs
//! against a temporary `$HOME` (never the real one).

use std::path::{Path, PathBuf};
use std::process::Command;

use claude_core::rates::Rates;
use claude_core::transcript;
use cost_forensics::analyze::{self, Options};
use serde_json::Value;

fn golden() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/golden")
}

fn micro(v: &Value) -> i64 {
    (v.as_f64().unwrap_or_else(|| panic!("not a number: {v}")) * 1e6).round() as i64
}

fn expected() -> Value {
    serde_json::from_str(&std::fs::read_to_string(golden().join("expected.json")).unwrap()).unwrap()
}

fn report(rates: bool) -> Value {
    let g = golden();
    let files = transcript::discover_path(&g.join("transcript.jsonl"), None).unwrap();
    let sessions: Vec<_> = files
        .iter()
        .map(|f| transcript::parse_session(f).unwrap())
        .collect();
    let r = rates.then(|| Rates::load(&g.join("rates.json")).unwrap());
    serde_json::to_value(analyze::analyze(&sessions, r.as_ref(), &Options::default())).unwrap()
}

fn cause<'a>(r: &'a Value, kind: &str) -> &'a Value {
    r["causes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == kind)
        .unwrap_or_else(|| panic!("missing cause {kind}"))
}

fn rec<'a>(r: &'a Value, kind: &str) -> &'a Value {
    r["recommendations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == kind)
        .unwrap_or_else(|| panic!("missing recommendation {kind}"))
}

#[test]
fn detectors_match_oracle() {
    let r = report(true);
    let e = expected();
    let (s, es) = (&r["summary"], &e["summary"]);
    assert_eq!(s["schemaVersion"], Value::Null);
    assert_eq!(r["schemaVersion"], 1);
    assert_eq!(s["sessionsAnalyzed"], 1);
    assert_eq!(s["totalTurns"], es["totalTurns"]);
    assert_eq!(s["avgTurn1PrefixTokens"], es["avgTurn1PrefixTokens"]);
    for k in ["totalCostUsd", "executorCostUsd", "advisorCostUsd"] {
        assert_eq!(micro(&s[k]), micro(&es[k]), "{k}");
    }
    let ec = &e["causes"];
    let cliff = cause(&r, "cache_cliff");
    assert_eq!(
        micro(&cliff["costUsd"]),
        micro(&ec["cache_cliff"]["costUsd"])
    );
    assert_eq!(cliff["occurrences"], ec["cache_cliff"]["occurrences"]);
    let ttls: Vec<&str> = cliff["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["observedTtl"].as_str().unwrap())
        .collect();
    assert!(ttls.contains(&"1h") && ttls.contains(&"5m"), "{ttls:?}");

    let adv = cause(&r, "advisor_share");
    assert_eq!(
        micro(&adv["costUsd"]),
        micro(&ec["advisor_share"]["costUsd"])
    );
    assert_eq!(adv["evidence"][0]["model"], "claude-fable-5-2");
    assert_eq!(
        micro(&adv["evidence"][0]["costUsd"]),
        micro(&ec["advisor_share"]["byModel"]["claude-fable-5-2"])
    );
    assert_eq!(
        micro(&cause(&r, "static_prefix_tax")["costUsd"]),
        micro(&ec["static_prefix_tax"]["costUsd"])
    );
    let tier = cause(&r, "context_tier_jump");
    assert_eq!(
        micro(&tier["costUsd"]),
        micro(&ec["context_tier_jump"]["costUsd"])
    );
    assert_eq!(tier["occurrences"], ec["context_tier_jump"]["occurrences"]);
    let ka = &cause(&r, "cache_keepalive")["evidence"][0];
    for k in ["spentUsd", "avoidedRewriteUsd", "netUsd"] {
        assert_eq!(micro(&ka[k]), micro(&ec["cache_keepalive"][k]), "{k}");
    }

    // Causes ranked by $ descending.
    let costs: Vec<i64> = r["causes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| micro(&c["costUsd"]))
        .collect();
    assert!(costs.windows(2).all(|w| w[0] >= w[1]), "{costs:?}");
}

#[test]
fn counterfactuals_are_bounded_and_honest() {
    let r = report(true);
    let e = &expected()["recommendations"];
    let cliff = rec(&r, "fresh_thread_after_cliff");
    let ec = &e["fresh_thread_after_cliff"];
    assert_eq!(micro(&cliff["savingsUsdMin"]), micro(&ec["savingsUsdMin"]));
    assert_eq!(micro(&cliff["savingsUsdMax"]), micro(&ec["savingsUsdMax"]));
    // Negative at one bound, positive at another: never a point estimate.
    assert_eq!(cliff["status"], "inconclusive");
    assert!(cliff["reason"].as_str().unwrap().contains("sign flips"));
    assert_eq!(cliff["assumptions"]["observedTtl"], "5m+1h");
    assert_eq!(
        cliff["assumptions"]["handoffTokensRange"],
        serde_json::json!([8000, 25000])
    );
    assert_eq!(
        cliff["assumptions"]["advisorIncluded"],
        serde_json::json!([false, true])
    );

    let tier = rec(&r, "fresh_thread_before_tier");
    let et = &e["fresh_thread_before_tier"];
    assert_eq!(micro(&tier["savingsUsdMin"]), micro(&et["savingsUsdMin"]));
    assert_eq!(micro(&tier["savingsUsdMax"]), micro(&et["savingsUsdMax"]));
    assert_eq!(tier["status"], "actionable");
    let total = r["summary"]["totalCostUsd"].as_f64().unwrap();
    let pct = tier["savingsUsdMin"].as_f64().unwrap() / total * 100.0;
    assert!((tier["savingsPctMin"].as_f64().unwrap() - pct).abs() < 0.01);
}

#[test]
fn token_only_without_rates() {
    let r = report(false);
    assert_eq!(r["rates"]["source"], "none");
    assert_eq!(r["summary"]["totalCostUsd"], 0.0);
    assert!(
        r["summary"]["executorTokens"]["cacheRead"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        cause(&r, "cache_cliff")["occurrences"],
        2,
        "cliffs still found by tokens"
    );
    assert!(r["recommendations"].as_array().unwrap().is_empty());
    assert!(r["warnings"][0].as_str().unwrap().contains("token-only"));
}

fn run(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_cost-forensics"))
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_json_schema_v1() {
    let home = tempfile::tempdir().unwrap();
    let g = golden();
    let (ok, out, err) = run(
        home.path(),
        &[
            "analyze",
            "--path",
            g.join("transcript.jsonl").to_str().unwrap(),
            "--rates",
            g.join("rates.json").to_str().unwrap(),
            "--json",
        ],
    );
    assert!(ok, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["schemaVersion"], 1);
    for k in ["source", "fetchedAt", "sha256"] {
        assert!(v["rates"][k].is_string(), "rates.{k}");
    }
    assert_eq!(v["rates"]["sha256"].as_str().unwrap().len(), 64);
    for k in [
        "sessionsAnalyzed",
        "totalTurns",
        "totalCostUsd",
        "executorCostUsd",
        "advisorCostUsd",
        "cacheHitRate",
        "avgTurn1PrefixTokens",
    ] {
        assert!(v["summary"][k].is_number(), "summary.{k}");
    }
    for c in v["causes"].as_array().unwrap() {
        for k in [
            "kind",
            "title",
            "costUsd",
            "shareOfTotalPct",
            "occurrences",
            "evidence",
        ] {
            assert!(!c[k].is_null(), "cause.{k}");
        }
    }
    for r in v["recommendations"].as_array().unwrap() {
        for k in [
            "kind",
            "status",
            "summary",
            "savingsUsdMin",
            "savingsUsdMax",
            "savingsPctMin",
            "savingsPctMax",
            "assumptions",
            "reason",
        ] {
            assert!(!r[k].is_null(), "recommendation.{k}");
        }
        assert!(["actionable", "inconclusive"].contains(&r["status"].as_str().unwrap()));
    }
    assert!(v.get("turns").is_none(), "turns only in `session`");
}

#[test]
fn cli_missing_rates_and_tandem_cache() {
    let home = tempfile::tempdir().unwrap();
    let g = golden();
    let t = g.join("transcript.jsonl");
    let (ok, out, _) = run(
        home.path(),
        &["analyze", "--path", t.to_str().unwrap(), "--json"],
    );
    assert!(ok);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["rates"]["source"], "none");

    // Tandem's cache wrapper in $HOME is picked up when --rates is omitted.
    let cache = home.path().join(".t3/userdata/usage-model-rates.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let doc = std::fs::read_to_string(g.join("rates.json")).unwrap();
    std::fs::write(
        &cache,
        format!(r#"{{"fetchedAtMs":1796309400000,"document":{doc}}}"#),
    )
    .unwrap();
    let (ok, out, _) = run(home.path(), &["session", t.to_str().unwrap(), "--json"]);
    assert!(ok);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["rates"]["fetchedAt"], "2026-12-03T14:50:00Z");
    assert!(v["summary"]["totalCostUsd"].as_f64().unwrap() > 0.0);
    assert_eq!(v["turns"].as_array().unwrap().len(), 13);

    // Human output and an empty default projects root never crash.
    let (ok, out, err) = run(home.path(), &["analyze"]);
    assert!(ok, "{err}");
    assert!(out.contains("0 sessions"), "{out}");
    let (ok, _, err) = run(home.path(), &["session", "/nonexistent.jsonl"]);
    assert!(!ok && err.contains("not a transcript file"));
    let (ok, _, err) = run(home.path(), &["analyze", "--since", "soon"]);
    assert!(!ok && err.contains("invalid --since"));
}
