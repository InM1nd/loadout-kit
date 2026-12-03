//! Prices every turn, runs the root-cause detectors and builds honest
//! counterfactual recommendations with explicit sensitivity bounds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, UNIX_EPOCH};

use claude_core::pricing::{self, CategoryCost, TokenRates};
use claude_core::rates::{Rates, RatesMeta};
use claude_core::time;
use claude_core::transcript::{Session, Ttl, Turn};
use claude_core::usage::TokenCounts;
use serde::Serialize;
use serde_json::{Value, json};

pub const SCHEMA_VERSION: u32 = 1;
/// A cliff needs a cached context worth caching (Anthropic's minimum
/// cacheable prefix is 1024–4096 tokens depending on the model).
const MIN_CLIFF_CONTEXT: u64 = 2048;
/// A cliff rewrites at least this share of the previous context.
const CLIFF_REWRITE_RATIO: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct Options {
    /// Evidence rows kept per cause.
    pub top: usize,
    /// Handoff note size bounds `K` for fresh-thread counterfactuals.
    pub handoff_tokens: (u64, u64),
    /// Include the per-turn table (`session` subcommand).
    pub turns: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            top: 5,
            handoff_tokens: (8_000, 25_000),
            turns: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub schema_version: u32,
    pub rates: RatesMeta,
    pub summary: Summary,
    pub causes: Vec<Cause>,
    pub recommendations: Vec<Recommendation>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub sessions_analyzed: usize,
    pub total_turns: usize,
    pub total_cost_usd: f64,
    pub executor_cost_usd: f64,
    pub advisor_cost_usd: f64,
    /// `cache_read / (input + cache_read + cache_creation)`, executor + advisor.
    pub cache_hit_rate: f64,
    /// Mean main-thread Turn-1 prefix across sessions.
    pub avg_turn1_prefix_tokens: u64,
    pub executor_tokens: TokenCounts,
    pub advisor_tokens: TokenCounts,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cause {
    pub kind: String,
    pub title: String,
    pub cost_usd: f64,
    pub share_of_total_pct: f64,
    pub occurrences: usize,
    pub evidence: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Assumptions {
    /// TTLs observed on the turns the recommendation is based on.
    pub observed_ttl: String,
    pub handoff_tokens_range: [u64; 2],
    /// Advisor settings evaluated as sensitivity bounds.
    pub advisor_included: Vec<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recommendation {
    pub kind: String,
    /// `actionable` (positive at every bound) or `inconclusive` (sign flips).
    pub status: String,
    pub summary: String,
    pub savings_usd_min: f64,
    pub savings_usd_max: f64,
    pub savings_pct_min: f64,
    pub savings_pct_max: f64,
    pub assumptions: Assumptions,
    pub reason: String,
}

/// Round to whole microdollars so JSON output is stable.
pub fn usd(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

fn pct(part: f64, total: f64) -> f64 {
    if total > 0.0 {
        (part / total * 10_000.0).round() / 100.0
    } else {
        0.0
    }
}

fn ts(ms: i64) -> String {
    time::rfc3339(UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64))
}

fn ttl_label(set: &BTreeSet<Ttl>) -> String {
    match set.len() {
        0 => "none".into(),
        _ => set.iter().map(|t| t.label()).collect::<Vec<_>>().join("+"),
    }
}

#[derive(Debug, Default, Clone)]
struct TurnCost {
    exec: CategoryCost,
    /// Applied executor rates (with tier and speed).
    rates: Option<TokenRates>,
    untiered: Option<TokenRates>,
    tier: Option<u64>,
    exec_surcharge: f64,
    advisor: f64,
    advisor_surcharge: f64,
    /// Cost of each advisor call, aligned with `Turn::advisor`.
    advisor_calls: Vec<f64>,
}

fn price_turn(rates: Option<&Rates>, t: &Turn, unpriced: &mut BTreeSet<String>) -> TurnCost {
    let mut c = TurnCost::default();
    let Some(rates) = rates else {
        return c;
    };
    match rates.get(&t.model) {
        Some(rate) => {
            let p = pricing::price_calls(rate, t.executor_calls(), t.fast);
            c.exec = p.cost;
            c.rates = Some(p.applied.rates);
            c.untiered = Some(rate.untiered(t.fast));
            c.tier = p.applied.tier_threshold;
            c.exec_surcharge = p.cost.total() - p.untiered_cost;
        }
        None if rates.table.is_unlisted(&t.model) => {
            unpriced.insert(t.model.clone());
        }
        None => {}
    }
    for a in &t.advisor {
        let model = a.model.as_deref().unwrap_or(&t.model);
        match rates.get(model) {
            Some(rate) => {
                let p = pricing::price(rate, &a.tokens, t.fast);
                c.advisor += p.cost.total();
                c.advisor_surcharge += p.cost.total() - p.untiered_cost;
                c.advisor_calls.push(p.cost.total());
            }
            None => {
                unpriced.insert(model.to_owned());
                c.advisor_calls.push(0.0);
            }
        }
    }
    c
}

/// A tiny turn that only re-reads a warm cache: a keepalive ping.
fn is_tiny(u: &TokenCounts) -> bool {
    u.output <= 32
        && u.input + u.cache_creation <= (u.prefix() / 50).max(1024)
        && u.cache_read >= 2048
}

struct Cliff {
    session: String,
    agent: Option<String>,
    index: usize,
    at_ms: i64,
    gap_ms: i64,
    ttl: Ttl,
    prev_ctx: u64,
    rewrite: u64,
    wasted_tokens: u64,
    wasted_usd: f64,
    cf: Option<CliffCf>,
}

/// Inputs for the fresh-thread counterfactual of one cliff.
struct CliffCf {
    turn1_prefix: u64,
    eff_write: f64,
    output_rate: f64,
    /// `(cache_read tokens, read rate)` of later turns until the next cliff.
    later_reads: Vec<(u64, f64)>,
    /// `(advisor cost, executor prefix)` from the cliff until the next cliff.
    advisor: Vec<(f64, u64)>,
}

impl Cliff {
    /// Savings of starting a fresh thread with a `k`-token handoff instead of
    /// returning to the cold session. Negative when the handoff costs more.
    fn saving(&self, k: u64, advisor: bool) -> f64 {
        let Some(cf) = &self.cf else { return 0.0 };
        let new_ctx = (cf.turn1_prefix + k) as f64;
        let write = (self.wasted_tokens as f64 - new_ctx) * cf.eff_write;
        let delta = self.prev_ctx as f64 - new_ctx;
        let reads: f64 = cf
            .later_reads
            .iter()
            .map(|&(r, rate)| delta.min(r as f64) * rate)
            .sum();
        let adv: f64 = if advisor {
            cf.advisor
                .iter()
                .map(|&(c, prefix)| c * (delta / prefix.max(1) as f64).clamp(-1.0, 1.0))
                .sum()
        } else {
            0.0
        };
        write + reads + adv - k as f64 * cf.output_rate
    }
}

struct TierChain {
    turn1_prefix: u64,
    first_prefix: u64,
    ttls: BTreeSet<Ttl>,
    /// `(prefix, threshold, exec surcharge, advisor surcharge)` per tiered turn.
    tiered: Vec<(u64, u64, f64, f64)>,
    untiered: Option<TokenRates>,
}

impl TierChain {
    /// Savings of starting fresh right before the first tier crossing: tier
    /// surcharges avoided on turns that would fall back under the threshold,
    /// minus writing the handoff and the new thread's prefix.
    fn saving(&self, k: u64, advisor: bool) -> f64 {
        let Some(r) = self.untiered else { return 0.0 };
        let new_ctx = self.turn1_prefix + k;
        let delta = self.first_prefix as f64 - new_ctx as f64;
        let avoided: f64 = self
            .tiered
            .iter()
            .filter(|(prefix, thr, _, _)| *prefix as f64 - delta <= *thr as f64)
            .map(|(_, _, e, a)| e + if advisor { *a } else { 0.0 })
            .sum();
        avoided - k as f64 * r.output - new_ctx as f64 * (r.cache_write_5m - r.cache_read)
    }
}

struct Acc {
    sessions: usize,
    turns: usize,
    exec_tokens: TokenCounts,
    adv_tokens: TokenCounts,
    exec_cost: f64,
    adv_cost: f64,
    turn1: Vec<u64>,
    cliffs: Vec<Cliff>,
    ping_spent: f64,
    ping_saved: f64,
    pings: Vec<Value>,
    ping_count: usize,
    prefix_rows: Vec<(f64, u64, Value)>,
    prefix_tax_usd: f64,
    prefix_tax_tokens: u64,
    tier_rows: Vec<(f64, Value)>,
    tier_turns: usize,
    tier_surcharge: f64,
    tier_chains: Vec<TierChain>,
    advisor_by_model: BTreeMap<String, (usize, TokenCounts, f64)>,
    turn_rows: Vec<Value>,
    unpriced: BTreeSet<String>,
}

pub fn analyze(sessions: &[Session], rates: Option<&Rates>, opts: &Options) -> Report {
    let mut acc = Acc {
        sessions: 0,
        turns: 0,
        exec_tokens: TokenCounts::default(),
        adv_tokens: TokenCounts::default(),
        exec_cost: 0.0,
        adv_cost: 0.0,
        turn1: Vec::new(),
        cliffs: Vec::new(),
        ping_spent: 0.0,
        ping_saved: 0.0,
        pings: Vec::new(),
        ping_count: 0,
        prefix_rows: Vec::new(),
        prefix_tax_usd: 0.0,
        prefix_tax_tokens: 0,
        tier_rows: Vec::new(),
        tier_turns: 0,
        tier_surcharge: 0.0,
        tier_chains: Vec::new(),
        advisor_by_model: BTreeMap::new(),
        turn_rows: Vec::new(),
        unpriced: BTreeSet::new(),
    };
    let mut malformed = 0;
    for s in sessions.iter().filter(|s| !s.turns.is_empty()) {
        acc.sessions += 1;
        malformed += s.malformed_lines;
        let (mut tax_usd, mut tax_tokens, mut turn1) = (0.0, 0u64, 0u64);
        for (agent, turns) in s.chains() {
            let costs: Vec<TurnCost> = turns
                .iter()
                .map(|t| price_turn(rates, t, &mut acc.unpriced))
                .collect();
            let p1 = turns[0].context();
            if agent.is_none() {
                turn1 = p1;
                acc.turn1.push(p1);
            }
            chain(&mut acc, s, agent, &turns, &costs, opts);
            for (t, c) in turns.iter().zip(&costs).skip(1) {
                // Every executor call re-reads the Turn-1 prefix.
                let tokens: u64 = t
                    .executor_calls()
                    .iter()
                    .map(|u| p1.min(u.cache_read))
                    .sum();
                tax_tokens += tokens;
                tax_usd += tokens as f64 * c.rates.map_or(0.0, |r| r.cache_read);
            }
        }
        acc.prefix_tax_usd += tax_usd;
        acc.prefix_tax_tokens += tax_tokens;
        acc.prefix_rows.push((
            tax_usd,
            tax_tokens,
            json!({"session": s.id, "project": s.project, "turn1PrefixTokens": turn1,
                   "turns": s.turns.len(), "taxTokens": tax_tokens, "taxUsd": usd(tax_usd)}),
        ));
    }
    build_report(acc, malformed, rates, opts)
}

fn chain(
    acc: &mut Acc,
    s: &Session,
    agent: Option<&str>,
    turns: &[&Turn],
    costs: &[TurnCost],
    opts: &Options,
) {
    let p1 = turns[0].context();
    let mut ttl: Option<Ttl> = None;
    let mut ttls = BTreeSet::new();
    let mut cliff_idx: Vec<usize> = Vec::new();
    let mut ping = vec![false; turns.len()];
    let (mut last_real_end, mut last_real_ctx) = (turns[0].last_ms, turns[0].context());
    let mut tier = TierChain {
        turn1_prefix: p1,
        first_prefix: 0,
        ttls: BTreeSet::new(),
        tiered: Vec::new(),
        untiered: None,
    };
    for (i, (t, c)) in turns.iter().zip(costs).enumerate() {
        acc.turns += 1;
        acc.exec_tokens.add(&t.usage);
        acc.exec_cost += c.exec.total();
        acc.adv_cost += c.advisor;
        for (j, a) in t.advisor.iter().enumerate() {
            acc.adv_tokens.add(&a.tokens);
            let m = a.model.clone().unwrap_or_else(|| t.model.clone());
            let e = acc.advisor_by_model.entry(m).or_default();
            e.0 += 1;
            e.1.add(&a.tokens);
            e.2 += c.advisor_calls.get(j).copied().unwrap_or(0.0);
        }
        let gap = if i > 0 {
            t.first_ms - turns[i - 1].last_ms
        } else {
            0
        };
        let mut flags: Vec<&str> = Vec::new();
        if i > 0 {
            let prev = turns[i - 1];
            let prev_ctx = prev.context();
            if let Some(ttl) = ttl {
                let u = &t.usage;
                if gap > ttl.ms()
                    && prev_ctx >= MIN_CLIFF_CONTEXT
                    && u.cache_creation as f64 >= CLIFF_REWRITE_RATIO * prev_ctx as f64
                {
                    let wasted_tokens = u.cache_creation.min(prev_ctx);
                    let cf = c.rates.map(|r| {
                        let eff_write = c.exec.cache_write / u.cache_creation as f64;
                        (r, eff_write)
                    });
                    let wasted_usd =
                        cf.map_or(0.0, |(r, w)| wasted_tokens as f64 * (w - r.cache_read));
                    acc.cliffs.push(Cliff {
                        session: s.id.clone(),
                        agent: agent.map(str::to_owned),
                        index: i,
                        at_ms: t.first_ms,
                        gap_ms: gap,
                        ttl,
                        prev_ctx,
                        rewrite: u.cache_creation,
                        wasted_tokens,
                        wasted_usd,
                        cf: cf.map(|(r, eff_write)| CliffCf {
                            turn1_prefix: p1,
                            eff_write,
                            output_rate: r.output,
                            later_reads: Vec::new(),
                            advisor: Vec::new(),
                        }),
                    });
                    cliff_idx.push(i);
                    flags.push("cliff");
                } else if is_tiny(u) && gap <= ttl.ms() && gap * 2 >= ttl.ms() {
                    ping[i] = true;
                    acc.ping_count += 1;
                    acc.ping_spent += c.exec.total() + c.advisor;
                    acc.pings
                        .push(json!({"session": s.id, "agent": agent, "turn": i,
                        "at": ts(t.first_ms), "gapSeconds": gap / 1000, "ttl": ttl.label(),
                        "costUsd": usd(c.exec.total() + c.advisor)}));
                    flags.push("keepalive");
                } else if ping[i - 1]
                    && gap <= ttl.ms()
                    && t.first_ms - last_real_end > ttl.ms()
                    && let Some(r) = c.rates
                {
                    // The ping run kept this context warm past the TTL.
                    let write = match ttl {
                        Ttl::OneHour => r.cache_write_1h,
                        Ttl::FiveMinutes => r.cache_write_5m,
                    };
                    acc.ping_saved +=
                        u.cache_read.min(last_real_ctx) as f64 * (write - r.cache_read);
                }
            }
        }
        if !ping[i] {
            last_real_end = t.last_ms;
            last_real_ctx = t.context();
        }
        if let Some(thr) = c.tier {
            flags.push("tier");
            acc.tier_turns += 1;
            acc.tier_surcharge += c.exec_surcharge + c.advisor_surcharge;
            if tier.tiered.is_empty() {
                tier.first_prefix = t.context();
                tier.untiered = c.untiered;
                acc.tier_rows.push((
                    0.0,
                    json!({"session": s.id, "agent": agent, "turn": i, "at": ts(t.first_ms),
                           "promptTokens": t.context(), "thresholdTokens": thr}),
                ));
            }
            tier.tiered
                .push((t.context(), thr, c.exec_surcharge, c.advisor_surcharge));
        }
        if let Some(o) = t.observed_ttl() {
            ttl = Some(o);
            ttls.insert(o);
        }
        if opts.turns {
            let u = &t.usage;
            acc.turn_rows.push(json!({
                "session": s.id, "agent": agent, "turn": i, "at": ts(t.first_ms),
                "gapSeconds": gap / 1000, "model": t.model, "fast": t.fast,
                "input": u.input, "cacheRead": u.cache_read,
                "cacheWrite5m": u.cache_creation - u.cache_creation_1h.min(u.cache_creation),
                "cacheWrite1h": u.cache_creation_1h, "output": u.output,
                "ttl": t.observed_ttl().map(Ttl::label),
                "advisorCalls": t.advisor.len(),
                "costUsd": usd(c.exec.total()), "advisorCostUsd": usd(c.advisor),
                "tierThresholdTokens": c.tier, "flags": flags,
            }));
        }
    }
    // Later reads / advisor costs belong to the most recent cliff.
    let first_cliff = acc.cliffs.len() - cliff_idx.len();
    for (n, &ci) in cliff_idx.iter().enumerate() {
        let end = cliff_idx.get(n + 1).copied().unwrap_or(turns.len());
        if let Some(cf) = acc.cliffs[first_cliff + n].cf.as_mut() {
            for j in ci..end {
                let r = costs[j].rates.map_or(0.0, |r| r.cache_read);
                if j > ci {
                    let calls = turns[j].executor_calls();
                    cf.later_reads
                        .extend(calls.iter().map(|u| (u.cache_read, r)));
                }
                if costs[j].advisor > 0.0 {
                    cf.advisor.push((costs[j].advisor, turns[j].context()));
                }
            }
        }
    }
    if !tier.tiered.is_empty() {
        let surcharge: f64 = tier.tiered.iter().map(|(_, _, e, a)| e + a).sum();
        if let Some(row) = acc.tier_rows.last_mut() {
            row.0 = surcharge;
            row.1["tieredTurns"] = json!(tier.tiered.len());
            row.1["surchargeUsd"] = json!(usd(surcharge));
        }
        tier.ttls = ttls;
        acc.tier_chains.push(tier);
    }
}

fn top_rows(mut rows: Vec<(f64, Value)>, top: usize) -> Vec<Value> {
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().take(top).map(|(_, v)| v).collect()
}

/// Evaluate a counterfactual across every (K, advisor) bound.
fn bounded(
    kind: &str,
    summary: String,
    total: f64,
    ttls: &BTreeSet<Ttl>,
    k: (u64, u64),
    has_advisor: bool,
    f: impl Fn(u64, bool) -> f64,
) -> Option<Recommendation> {
    let advisor_bounds: Vec<bool> = if has_advisor {
        vec![false, true]
    } else {
        vec![false]
    };
    let mut points = Vec::new();
    for &kk in &[k.0, k.1] {
        for &a in &advisor_bounds {
            points.push((kk, a, f(kk, a)));
        }
    }
    let min = points.iter().map(|p| p.2).fold(f64::INFINITY, f64::min);
    let max = points.iter().map(|p| p.2).fold(f64::NEG_INFINITY, f64::max);
    if max <= 0.0 {
        // Never saves money under any bound: not worth recommending.
        return None;
    }
    let (status, reason) = if min > 0.0 {
        (
            "actionable",
            "savings stay positive at every handoff-size and advisor bound".to_owned(),
        )
    } else {
        let losing: Vec<String> = points
            .iter()
            .filter(|p| p.2 <= 0.0)
            .map(|p| format!("K={} advisor={}", p.0, if p.1 { "on" } else { "off" }))
            .collect();
        (
            "inconclusive",
            format!(
                "savings sign flips across bounds (non-positive at {})",
                losing.join(", ")
            ),
        )
    };
    Some(Recommendation {
        kind: kind.into(),
        status: status.into(),
        summary,
        savings_usd_min: usd(min),
        savings_usd_max: usd(max),
        savings_pct_min: pct(min, total),
        savings_pct_max: pct(max, total),
        assumptions: Assumptions {
            observed_ttl: ttl_label(ttls),
            handoff_tokens_range: [k.0, k.1],
            advisor_included: advisor_bounds,
        },
        reason,
    })
}

fn build_report(acc: Acc, malformed: usize, rates: Option<&Rates>, opts: &Options) -> Report {
    let total = acc.exec_cost + acc.adv_cost;
    let mut causes = Vec::new();
    let mut warnings = Vec::new();

    let cliff_usd: f64 = acc.cliffs.iter().map(|c| c.wasted_usd).sum();
    if !acc.cliffs.is_empty() {
        let rows = acc
            .cliffs
            .iter()
            .map(|c| {
                (
                    c.wasted_usd + c.wasted_tokens as f64 * 1e-12,
                    json!({"session": c.session, "agent": c.agent, "turn": c.index,
                           "at": ts(c.at_ms), "gapSeconds": c.gap_ms / 1000, "observedTtl": c.ttl.label(),
                           "prevContextTokens": c.prev_ctx, "rewriteTokens": c.rewrite,
                           "wastedTokens": c.wasted_tokens, "wastedUsd": usd(c.wasted_usd)}),
                )
            })
            .collect();
        causes.push(Cause {
            kind: "cache_cliff".into(),
            title: "Observed-TTL cache cliffs: returned after the cache expired and rewrote the context".into(),
            cost_usd: usd(cliff_usd),
            share_of_total_pct: pct(cliff_usd, total),
            occurrences: acc.cliffs.len(),
            evidence: top_rows(rows, opts.top),
        });
    }

    if !acc.advisor_by_model.is_empty() {
        let calls: usize = acc.advisor_by_model.values().map(|v| v.0).sum();
        let rows = acc
            .advisor_by_model
            .iter()
            .map(|(m, (n, tok, cost))| {
                (
                    *cost,
                    json!({"model": m, "calls": n, "tokens": tok, "costUsd": usd(*cost),
                           "shareOfTotalPct": pct(*cost, total)}),
                )
            })
            .collect();
        causes.push(Cause {
            kind: "advisor_share".into(),
            title: "Advisor cost share: advisor_message iterations billed on top of the executor"
                .into(),
            cost_usd: usd(acc.adv_cost),
            share_of_total_pct: pct(acc.adv_cost, total),
            occurrences: calls,
            evidence: top_rows(rows, opts.top),
        });
    }

    if acc.prefix_tax_tokens > 0 {
        let read_total = acc.exec_tokens.cache_read;
        let rows = acc
            .prefix_rows
            .into_iter()
            .map(|(u, t, v)| (u + t as f64 * 1e-12, v))
            .collect();
        causes.push(Cause {
            kind: "static_prefix_tax".into(),
            title: format!(
                "Static prefix tax: Turn-1 prefix re-read every turn ({:.1}% of cache reads)",
                pct(acc.prefix_tax_tokens as f64, read_total as f64)
            ),
            cost_usd: usd(acc.prefix_tax_usd),
            share_of_total_pct: pct(acc.prefix_tax_usd, total),
            occurrences: acc.sessions,
            evidence: {
                let mut ev = vec![json!({
                    "taxTokens": acc.prefix_tax_tokens,
                    "totalCacheReadTokens": read_total,
                    "shareOfCacheReadPct": pct(acc.prefix_tax_tokens as f64, read_total as f64),
                })];
                ev.extend(top_rows(rows, opts.top));
                ev
            },
        });
    }

    if acc.tier_turns > 0 {
        causes.push(Cause {
            kind: "context_tier_jump".into(),
            title: "Context-tier jumps: prompts above a tiered-pricing threshold bill every token at the higher rate".into(),
            cost_usd: usd(acc.tier_surcharge),
            share_of_total_pct: pct(acc.tier_surcharge, total),
            occurrences: acc.tier_turns,
            evidence: top_rows(acc.tier_rows, opts.top),
        });
    }

    if acc.ping_count > 0 {
        let net = acc.ping_saved - acc.ping_spent;
        let mut ev = vec![
            json!({"pings": acc.ping_count, "spentUsd": usd(acc.ping_spent),
            "avoidedRewriteUsd": usd(acc.ping_saved), "netUsd": usd(net)}),
        ];
        ev.extend(acc.pings.into_iter().take(opts.top));
        causes.push(Cause {
            kind: "cache_keepalive".into(),
            title: if net >= 0.0 {
                "Cache keepalive pings: paid for themselves by avoiding cold rewrites".into()
            } else {
                "Cache keepalive pings: cost more than the rewrites they avoided".into()
            },
            cost_usd: usd((-net).max(0.0)),
            share_of_total_pct: pct((-net).max(0.0), total),
            occurrences: acc.ping_count,
            evidence: ev,
        });
    }
    causes.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then(b.occurrences.cmp(&a.occurrences))
    });

    let mut recommendations = Vec::new();
    if rates.is_some() {
        let k = opts.handoff_tokens;
        if !acc.cliffs.is_empty() {
            let ttls: BTreeSet<Ttl> = acc.cliffs.iter().map(|c| c.ttl).collect();
            let has_adv = acc
                .cliffs
                .iter()
                .any(|c| c.cf.as_ref().is_some_and(|cf| !cf.advisor.is_empty()));
            recommendations.extend(bounded(
                "fresh_thread_after_cliff",
                format!(
                    "Start a fresh thread with a handoff note instead of returning to a cold session after a TTL cliff ({} cliffs)",
                    acc.cliffs.len()
                ),
                total,
                &ttls,
                k,
                has_adv,
                |kk, a| acc.cliffs.iter().map(|c| c.saving(kk, a)).sum(),
            ));
        }
        if !acc.tier_chains.is_empty() {
            let ttls: BTreeSet<Ttl> = acc
                .tier_chains
                .iter()
                .flat_map(|c| c.ttls.iter().copied())
                .collect();
            let has_adv = acc
                .tier_chains
                .iter()
                .any(|c| c.tiered.iter().any(|t| t.3 != 0.0));
            recommendations.extend(bounded(
                "fresh_thread_before_tier",
                format!(
                    "Hand off to a fresh thread before the prompt crosses a pricing tier ({} threads crossed; counts tier surcharge only)",
                    acc.tier_chains.len()
                ),
                total,
                &ttls,
                k,
                has_adv,
                |kk, a| acc.tier_chains.iter().map(|c| c.saving(kk, a)).sum(),
            ));
        }
    }

    match rates {
        None => warnings.push(
            "no rates: token-only report (rates.source = \"none\"); pass --rates <litellm.json> for costs".into(),
        ),
        Some(_) if !acc.unpriced.is_empty() => warnings.push(format!(
            "unpriced models (not in rates file, counted as $0): {}",
            acc.unpriced.iter().cloned().collect::<Vec<_>>().join(", ")
        )),
        Some(_) => {}
    }
    if malformed > 0 {
        warnings.push(format!("{malformed} malformed JSONL lines skipped"));
    }

    let all = {
        let mut t = acc.exec_tokens;
        t.add(&acc.adv_tokens);
        t
    };
    Report {
        schema_version: SCHEMA_VERSION,
        rates: rates.map_or_else(RatesMeta::none, |r| r.meta.clone()),
        summary: Summary {
            sessions_analyzed: acc.sessions,
            total_turns: acc.turns,
            total_cost_usd: usd(total),
            executor_cost_usd: usd(acc.exec_cost),
            advisor_cost_usd: usd(acc.adv_cost),
            cache_hit_rate: if all.prefix() > 0 {
                (all.cache_read as f64 / all.prefix() as f64 * 10_000.0).round() / 10_000.0
            } else {
                0.0
            },
            avg_turn1_prefix_tokens: if acc.turn1.is_empty() {
                0
            } else {
                acc.turn1.iter().sum::<u64>() / acc.turn1.len() as u64
            },
            executor_tokens: acc.exec_tokens,
            advisor_tokens: acc.adv_tokens,
        },
        causes,
        recommendations,
        warnings,
        turns: opts.turns.then_some(acc.turn_rows),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(f: impl Fn(u64, bool) -> f64) -> Option<Recommendation> {
        let ttls = BTreeSet::from([Ttl::OneHour]);
        bounded("k", "s".into(), 10.0, &ttls, (8_000, 25_000), true, f)
    }

    #[test]
    fn bounds_classify_sign() {
        assert!(rec(|_, _| -1.0).is_none(), "never saves: no advice");
        let r = rec(|k, _| if k == 8_000 { 2.0 } else { 1.0 }).unwrap();
        assert_eq!(r.status, "actionable");
        assert_eq!((r.savings_usd_min, r.savings_usd_max), (1.0, 2.0));
        assert_eq!((r.savings_pct_min, r.savings_pct_max), (10.0, 20.0));
        let r = rec(|_, adv| if adv { 1.0 } else { -0.5 }).unwrap();
        assert_eq!(r.status, "inconclusive");
        assert!(r.reason.contains("advisor=off"), "{}", r.reason);
        assert_eq!(r.assumptions.observed_ttl, "1h");
    }

    /// Real advisor turn (claude-opus-5-5, two executor calls of ~80k each).
    const REAL_ADVISOR_USAGE: &str = r#"{"input_tokens":4,"cache_creation_input_tokens":4616,"cache_read_input_tokens":158133,"output_tokens":339,"cache_creation":{"ephemeral_1h_input_tokens":2933,"ephemeral_5m_input_tokens":0},"iterations":[{"type":"message","input_tokens":2,"output_tokens":182,"cache_read_input_tokens":77600,"cache_creation_input_tokens":2933,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":2933}},{"type":"advisor_message","model":"claude-opus-5-5","input_tokens":80689,"output_tokens":5488,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},{"type":"message","input_tokens":2,"output_tokens":157,"cache_read_input_tokens":80533,"cache_creation_input_tokens":1683,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1683}}]}"#;

    #[test]
    fn multi_iteration_turn_prices_each_call_without_false_tier() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p/s.jsonl");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            format!(
                r#"{{"type":"assistant","timestamp":"2026-12-03T10:00:00Z","requestId":"r1","message":{{"id":"m1","model":"claude-opus-5-5","usage":{REAL_ADVISOR_USAGE}}}}}"#
            ),
        )
        .unwrap();
        let files = claude_core::transcript::discover_path(&p, None).unwrap();
        let sessions = vec![claude_core::transcript::parse_session(&files[0]).unwrap()];
        // A 100k-tiered model: 5x input above 100k prompt tokens.
        let rates = Rates::from_bytes(
            br#"{"claude-opus-5-5":{"input_cost_per_token":1e-6,"output_cost_per_token":5e-6,
                "cache_read_input_token_cost":1e-7,"cache_creation_input_token_cost":1.25e-6,
                "cache_creation_input_token_cost_above_1hr":2e-6,
                "input_cost_per_token_above_100k_tokens":5e-6}}"#,
            "test".into(),
            "2026-12-03T00:00:00Z".into(),
        )
        .unwrap();
        let t = &sessions[0].turns[0];
        let rate = rates.get(&t.model).unwrap();
        assert_eq!(
            rate.rates_at(false, t.usage.prefix()).tier_threshold,
            Some(100_000),
            "the 162k roll-up alone would wrongly cross the tier"
        );

        let r = analyze(&sessions, Some(&rates), &Options::default());
        assert!(
            r.causes.iter().all(|c| c.kind != "context_tier_jump"),
            "each call is under 100k: no tier surcharge"
        );
        assert!(
            r.recommendations
                .iter()
                .all(|c| c.kind != "fresh_thread_before_tier")
        );
        // Both executor calls at base rates, 1h writes at the 1h rate.
        let exec = (2.0 + 2.0) * 1e-6
            + (77_600.0 + 80_533.0) * 1e-7
            + (2933.0 + 1683.0) * 2e-6
            + (182.0 + 157.0) * 5e-6;
        let advisor = 80_689.0 * 1e-6 + 5488.0 * 5e-6;
        assert_eq!(r.summary.executor_cost_usd, usd(exec));
        assert_eq!(r.summary.advisor_cost_usd, usd(advisor));
        assert_eq!(r.summary.total_cost_usd, usd(exec + advisor));
        let e = r.summary.executor_tokens;
        assert_eq!((e.cache_creation_1h, e.cache_creation_5m), (4616, 0));
        assert_eq!(e.cache_read, 158_133);
        assert_eq!(r.summary.avg_turn1_prefix_tokens, 82_218);
    }

    #[test]
    fn tiny_turn_heuristic() {
        let ping = TokenCounts {
            input: 1,
            cache_read: 50_000,
            output: 5,
            ..TokenCounts::default()
        };
        assert!(is_tiny(&ping));
        assert!(!is_tiny(&TokenCounts {
            output: 400,
            ..ping
        }));
        assert!(!is_tiny(&TokenCounts {
            cache_creation: 5_000,
            ..ping
        }));
    }
}
