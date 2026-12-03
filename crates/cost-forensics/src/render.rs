//! Human-readable report.

use std::fmt::Write;

use serde_json::Value;

use crate::analyze::Report;

fn money(x: f64) -> String {
    format!("${x:.4}")
}

/// `{"a":1,"b":"x","c":null}` → `a=1 b=x`.
fn fields(v: &Value) -> String {
    match v {
        Value::Object(m) => m
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k}={s}"),
                other => format!("{k}={other}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    }
}

pub fn human(r: &Report) -> String {
    let mut o = String::new();
    let s = &r.summary;
    let rates = if r.rates.source == "none" {
        "none (token-only)".to_owned()
    } else {
        format!("{} (fetched {})", r.rates.source, r.rates.fetched_at)
    };
    let _ = writeln!(
        o,
        "cost-forensics: {} sessions, {} turns; rates: {rates}",
        s.sessions_analyzed, s.total_turns
    );
    let adv_pct = if s.total_cost_usd > 0.0 {
        s.advisor_cost_usd / s.total_cost_usd * 100.0
    } else {
        0.0
    };
    let _ = writeln!(
        o,
        "total {}  executor {}  advisor {} ({adv_pct:.1}%)  cache hit {:.1}%  avg Turn-1 prefix {} tok",
        money(s.total_cost_usd),
        money(s.executor_cost_usd),
        money(s.advisor_cost_usd),
        s.cache_hit_rate * 100.0,
        s.avg_turn1_prefix_tokens
    );

    let _ = writeln!(o, "\nRoot causes (ranked by $):");
    if r.causes.is_empty() {
        let _ = writeln!(o, "  none detected");
    }
    for (i, c) in r.causes.iter().enumerate() {
        let _ = writeln!(
            o,
            "{:>3}. {} {} ({:.2}% of total) x{}\n     {}",
            i + 1,
            c.kind,
            money(c.cost_usd),
            c.share_of_total_pct,
            c.occurrences,
            c.title
        );
        for e in &c.evidence {
            let _ = writeln!(o, "       - {}", fields(e));
        }
    }

    let _ = writeln!(o, "\nRecommendations:");
    if r.recommendations.is_empty() {
        let _ = writeln!(o, "  none");
    }
    for rec in &r.recommendations {
        let a = &rec.assumptions;
        let adv: Vec<&str> = a
            .advisor_included
            .iter()
            .map(|b| if *b { "on" } else { "off" })
            .collect();
        let _ = writeln!(
            o,
            "  [{}] {}\n     savings {}..{} ({:.2}%..{:.2}%)\n     assumptions: observedTtl={} handoffTokens={}..{} advisor={}\n     reason: {}",
            rec.status,
            rec.summary,
            money(rec.savings_usd_min),
            money(rec.savings_usd_max),
            rec.savings_pct_min,
            rec.savings_pct_max,
            a.observed_ttl,
            a.handoff_tokens_range[0],
            a.handoff_tokens_range[1],
            adv.join("/"),
            rec.reason
        );
    }

    if let Some(turns) = &r.turns {
        let _ = writeln!(o, "\nTurns:");
        for t in turns {
            let _ = writeln!(o, "  {}", fields(t));
        }
    }

    if !r.warnings.is_empty() {
        let _ = writeln!(o, "\nWarnings:");
        for w in &r.warnings {
            let _ = writeln!(o, "  - {w}");
        }
    }
    o
}
