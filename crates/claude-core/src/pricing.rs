//! LiteLLM pricing engine. A faithful port of Tandem's `usagePricing.ts`:
//!
//! - missing cache rates fall back to input pricing (tiers scale by the base
//!   ratio), and a missing 1-hour cache-write rate to the 5-minute one;
//! - `input_cost_per_token_above_<N>k_tokens` context tiers bill *every*
//!   token of a request whose prompt exceeds the threshold at the tier rate;
//! - `fast` speed uses `provider_specific_entry.fast` as a multiplier, else
//!   the `_priority` fields;
//! - bare-name aliases prefer the model maker's own API (`anthropic/…`) over a
//!   cloud or reseller, and conflicting same-priority aliases are dropped;
//! - flex and batch variants are ignored (transcripts never record them).

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::usage::TokenCounts;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    /// 1-hour TTL cache writes; the 5-minute rate when unpublished.
    pub cache_write_1h: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedRates {
    pub standard: TokenRates,
    pub fast: Option<TokenRates>,
    /// Parsed only so alias merging matches Tandem; Claude transcripts never
    /// record an `ultrafast` speed.
    pub ultrafast: Option<TokenRates>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextTier {
    pub threshold_tokens: u64,
    pub rate: SpeedRates,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelRate {
    pub base: SpeedRates,
    /// Sorted by descending threshold.
    pub tiers: Vec<ContextTier>,
}

/// Rates that apply to one request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppliedRates {
    pub rates: TokenRates,
    /// Threshold of the context tier that applied, if any.
    pub tier_threshold: Option<u64>,
}

impl ModelRate {
    /// Tandem's `ratesAt`: the highest tier whose threshold the prompt exceeds;
    /// a tier without the requested speed keeps the base tier's rate for it.
    pub fn rates_at(&self, fast: bool, prompt_tokens: u64) -> AppliedRates {
        let tier = self
            .tiers
            .iter()
            .find(|t| prompt_tokens > t.threshold_tokens);
        let rates = if fast {
            tier.and_then(|t| t.rate.fast)
                .or(self.base.fast)
                .unwrap_or_else(|| tier.map_or(self.base.standard, |t| t.rate.standard))
        } else {
            tier.map_or(self.base.standard, |t| t.rate.standard)
        };
        AppliedRates {
            rates,
            tier_threshold: tier.map(|t| t.threshold_tokens),
        }
    }

    /// Rates ignoring context tiers (used to measure a tier's surcharge).
    pub fn untiered(&self, fast: bool) -> TokenRates {
        if fast {
            self.base.fast.unwrap_or(self.base.standard)
        } else {
            self.base.standard
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct CategoryCost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl CategoryCost {
    pub fn total(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output
    }

    pub fn add(&mut self, o: &CategoryCost) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.output += o.output;
    }
}

/// Tandem's `costByCategory`. Cache writes not reported as 1-hour are 5-minute.
pub fn cost(rates: &TokenRates, t: &TokenCounts) -> CategoryCost {
    let one_hour = t.cache_creation_1h.min(t.cache_creation);
    CategoryCost {
        input: t.input as f64 * rates.input,
        cache_read: t.cache_read as f64 * rates.cache_read,
        cache_write: (t.cache_creation - one_hour) as f64 * rates.cache_write_5m
            + one_hour as f64 * rates.cache_write_1h,
        output: t.output as f64 * rates.output,
    }
}

/// A priced request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Priced {
    pub cost: CategoryCost,
    pub applied: AppliedRates,
    /// Cost of the same tokens without context tiers.
    pub untiered_cost: f64,
}

pub fn price(rate: &ModelRate, t: &TokenCounts, fast: bool) -> Priced {
    let applied = rate.rates_at(fast, t.prefix());
    Priced {
        cost: cost(&applied.rates, t),
        applied,
        untiered_cost: cost(&rate.untiered(fast), t).total(),
    }
}

/// Price a turn's executor API calls one by one and sum them: each call
/// has its own prompt, so context tiers apply per call, never to the
/// multi-call roll-up. `applied` is the rate of the largest call.
pub fn price_calls(rate: &ModelRate, calls: &[TokenCounts], fast: bool) -> Priced {
    let context = calls.iter().map(TokenCounts::prefix).max().unwrap_or(0);
    let mut out = Priced {
        cost: CategoryCost::default(),
        applied: rate.rates_at(fast, context),
        untiered_cost: 0.0,
    };
    for t in calls {
        let p = price(rate, t, fast);
        out.cost.add(&p.cost);
        out.untiered_cost += p.untiered_cost;
    }
    out
}

/// Model names that are never billed or are generation-ambiguous.
const UNPRICEABLE_MODELS: &[&str] = &[
    "<synthetic>",
    "synthetic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
];

/// LiteLLM prefixes for the model makers' own APIs.
const FIRST_PARTY_PROVIDERS: &[&str] = &[
    "anthropic",
    "deepseek",
    "gemini",
    "meta",
    "mistral",
    "openai",
    "xai",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateTable {
    rates: HashMap<String, ModelRate>,
}

fn finite(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn read_token_rates(
    entry: &Map<String, Value>,
    suffix: &str,
    standard: Option<&TokenRates>,
    output_fallback: Option<f64>,
) -> Option<TokenRates> {
    let input = finite(entry.get(&format!("input_cost_per_token{suffix}")))?;
    let output =
        finite(entry.get(&format!("output_cost_per_token{suffix}"))).or(output_fallback)?;
    let cache_rate = |name: &str, field: fn(&TokenRates) -> f64, fallback: f64| {
        finite(entry.get(&format!("{name}{suffix}"))).unwrap_or_else(|| match standard {
            Some(s) if s.input > 0.0 => field(s) / s.input * input,
            _ => fallback,
        })
    };
    let cache_write_5m = cache_rate(
        "cache_creation_input_token_cost",
        |r| r.cache_write_5m,
        input,
    );
    Some(TokenRates {
        input,
        output,
        cache_read: cache_rate("cache_read_input_token_cost", |r| r.cache_read, input),
        cache_write_5m,
        cache_write_1h: cache_rate(
            "cache_creation_input_token_cost_above_1hr",
            |r| r.cache_write_1h,
            cache_write_5m,
        ),
    })
}

fn scale(r: &TokenRates, m: f64) -> TokenRates {
    TokenRates {
        input: r.input * m,
        output: r.output * m,
        cache_read: r.cache_read * m,
        cache_write_5m: r.cache_write_5m * m,
        cache_write_1h: r.cache_write_1h * m,
    }
}

fn fast_multiplier(entry: &Map<String, Value>) -> Option<f64> {
    finite(entry.get("provider_specific_entry")?.get("fast")).filter(|f| *f > 0.0)
}

fn read_speed_rates(entry: &Map<String, Value>, standard: TokenRates, suffix: &str) -> SpeedRates {
    SpeedRates {
        standard,
        fast: match fast_multiplier(entry) {
            Some(m) => Some(scale(&standard, m)),
            None => read_token_rates(entry, &format!("{suffix}_priority"), Some(&standard), None),
        },
        ultrafast: read_token_rates(entry, &format!("{suffix}_ultrafast"), Some(&standard), None),
    }
}

/// `input_cost_per_token_above_(\d{1,7})k_tokens(_priority|_ultrafast)?` → the digits.
fn tier_threshold_key(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("input_cost_per_token_above_")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=7).contains(&digits) {
        return None;
    }
    let tail = rest[digits..].strip_prefix("k_tokens")?;
    matches!(tail, "" | "_priority" | "_ultrafast").then(|| &rest[..digits])
}

/// Fields a tier omits fall back to base rates.
fn read_context_tiers(entry: &Map<String, Value>, base: &TokenRates) -> Vec<ContextTier> {
    let mut thresholds: Vec<&str> = Vec::new();
    for key in entry.keys() {
        if let Some(t) = tier_threshold_key(key)
            && !thresholds.contains(&t)
        {
            thresholds.push(t);
        }
    }
    let mut tiers: Vec<ContextTier> = thresholds
        .into_iter()
        .map(|t| {
            let suffix = format!("_above_{t}k_tokens");
            let standard =
                read_token_rates(entry, &suffix, Some(base), Some(base.output)).unwrap_or(*base);
            ContextTier {
                threshold_tokens: t.parse::<u64>().unwrap_or(0) * 1_000,
                rate: read_speed_rates(entry, standard, &suffix),
            }
        })
        .collect();
    tiers.sort_by_key(|t| std::cmp::Reverse(t.threshold_tokens));
    tiers
}

fn normalize_key(model: &str) -> String {
    model.trim().to_lowercase()
}

fn bare_model_name(key: &str) -> &str {
    key.rsplit_once('/').map_or(key, |(_, b)| b)
}

/// Only Bedrock's base ID gives a bare alias; regional IDs carry markups.
fn bedrock_base_model_name(key: &str) -> &str {
    key.strip_prefix("anthropic.").unwrap_or(key)
}

/// `claude-opus-5-5[1m]` → `claude-opus-5-5`.
fn strip_variant_suffix(key: &str) -> &str {
    key.split_once('[').map_or(key, |(k, _)| k)
}

fn same(a: Option<&TokenRates>, b: Option<&TokenRates>) -> bool {
    a == b
}

fn merge_speed_rates(a: &SpeedRates, b: &SpeedRates) -> Option<SpeedRates> {
    let fast = a.fast.or(b.fast);
    let ultrafast = a.ultrafast.or(b.ultrafast);
    let ok = a.standard == b.standard
        && same(fast.as_ref(), b.fast.or(fast).as_ref())
        && same(ultrafast.as_ref(), b.ultrafast.or(ultrafast).as_ref());
    ok.then_some(SpeedRates {
        standard: a.standard,
        fast,
        ultrafast,
    })
}

fn merge_context_tiers(a: &[ContextTier], b: &[ContextTier]) -> Option<Vec<ContextTier>> {
    if a.is_empty() {
        return Some(b.to_vec());
    }
    if b.is_empty() {
        return Some(a.to_vec());
    }
    if a.len() != b.len() {
        return None;
    }
    a.iter()
        .zip(b)
        .map(|(x, y)| {
            let rate = merge_speed_rates(&x.rate, &y.rate)?;
            (x.threshold_tokens == y.threshold_tokens).then_some(ContextTier {
                threshold_tokens: x.threshold_tokens,
                rate,
            })
        })
        .collect()
}

fn merge_alias_rate(a: &ModelRate, b: &ModelRate) -> Option<ModelRate> {
    Some(ModelRate {
        base: merge_speed_rates(&a.base, &b.base)?,
        tiers: merge_context_tiers(&a.tiers, &b.tiers)?,
    })
}

impl RateTable {
    /// Tandem's `parseRateTable`. Models missing input or output rates are
    /// dropped so cost is never understated by a partial entry.
    pub fn from_document(document: &Value) -> Self {
        let mut order: Vec<String> = Vec::new();
        let mut rates: HashMap<String, ModelRate> = HashMap::new();
        let Some(doc) = document.as_object() else {
            return Self::default();
        };
        for (name, raw) in doc {
            let Some(entry) = raw.as_object() else {
                continue;
            };
            let Some(standard) = read_token_rates(entry, "", None, None) else {
                continue;
            };
            let key = normalize_key(name);
            if key.is_empty() {
                continue;
            }
            let rate = ModelRate {
                base: read_speed_rates(entry, standard, ""),
                tiers: read_context_tiers(entry, &standard),
            };
            if rates.insert(key.clone(), rate).is_none() {
                order.push(key);
            }
        }

        // (alias, rate or None when same-priority entries conflict, first party)
        let mut candidates: Vec<(String, Option<ModelRate>, bool)> = Vec::new();
        for key in &order {
            let slash = key.find('/');
            let alias = match slash {
                None => bedrock_base_model_name(key),
                Some(_) => bare_model_name(key),
            };
            if alias.is_empty() || alias == key || rates.contains_key(alias) {
                continue;
            }
            let first_party = slash.is_some_and(|i| FIRST_PARTY_PROVIDERS.contains(&&key[..i]));
            let rate = &rates[key];
            match candidates.iter_mut().find(|(a, _, _)| a == alias) {
                None => candidates.push((alias.to_owned(), Some(rate.clone()), first_party)),
                Some(held) if first_party && !held.2 => {
                    *held = (alias.to_owned(), Some(rate.clone()), true);
                }
                Some(held) if first_party == held.2 => {
                    if let Some(h) = &held.1 {
                        held.1 = merge_alias_rate(h, rate);
                    }
                }
                Some(_) => {}
            }
        }
        for (alias, rate, _) in candidates {
            if let Some(rate) = rate {
                rates.insert(alias, rate);
            }
        }
        Self { rates }
    }

    pub fn len(&self) -> usize {
        self.rates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rates.is_empty()
    }

    /// Tandem's `lookupRate`: case-insensitive, `[1m]`-style variants priced
    /// at the base name, synthetic and bare family names unpriced.
    pub fn lookup(&self, model: &str) -> Option<&ModelRate> {
        let key = normalize_key(model);
        let key = strip_variant_suffix(&key);
        let bare = bare_model_name(key);
        if bare.is_empty() || UNPRICEABLE_MODELS.contains(&bare) {
            return None;
        }
        self.rates.get(key)
    }

    /// A priceable model the table has no rate for.
    pub fn is_unlisted(&self, model: &str) -> bool {
        let key = normalize_key(model);
        let bare = bare_model_name(strip_variant_suffix(&key));
        !bare.is_empty() && !UNPRICEABLE_MODELS.contains(&bare) && self.lookup(model).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn table(v: Value) -> RateTable {
        RateTable::from_document(&v)
    }

    fn tokens(input: u64, cache_read: u64, cc_5m: u64, cc_1h: u64, output: u64) -> TokenCounts {
        TokenCounts {
            input,
            cache_creation: cc_5m + cc_1h,
            cache_creation_5m: cc_5m,
            cache_creation_1h: cc_1h,
            cache_read,
            output,
        }
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    #[test]
    fn cache_fallbacks_follow_input_and_5m() {
        let t = table(json!({"m": {"input_cost_per_token": 2e-6, "output_cost_per_token": 1e-5}}));
        let r = t.lookup("m").unwrap().base.standard;
        assert_eq!(r.cache_read, 2e-6);
        assert_eq!(r.cache_write_5m, 2e-6);
        assert_eq!(r.cache_write_1h, 2e-6);
        let t = table(
            json!({"m": {"input_cost_per_token": 2e-6, "output_cost_per_token": 1e-5,
            "cache_creation_input_token_cost": 2.5e-6}}),
        );
        // 1h unpublished → the 5m write rate.
        assert_eq!(t.lookup("m").unwrap().base.standard.cache_write_1h, 2.5e-6);
    }

    #[test]
    fn drops_entries_without_input_or_output() {
        let t = table(json!({
            "sample_spec": {"input_cost_per_token": "doc"},
            "a": {"input_cost_per_token": 1e-6},
            "b": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6}
        }));
        assert_eq!(t.len(), 1);
        assert!(t.lookup("b").is_some());
    }

    #[test]
    fn context_tier_bills_every_token_at_tier_rate() {
        let t = table(json!({"m": {
            "input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6,
            "cache_read_input_token_cost": 1e-7, "cache_creation_input_token_cost": 1.25e-6,
            "cache_creation_input_token_cost_above_1hr": 2e-6,
            "input_cost_per_token_above_200k_tokens": 2e-6,
            "output_cost_per_token_above_200k_tokens": 7.5e-6,
            "cache_creation_input_token_cost_above_1hr_above_200k_tokens": 4e-6,
            "input_cost_per_token_above_100k_tokens_batches": 9.0
        }}));
        let rate = t.lookup("m").unwrap();
        assert_eq!(rate.tiers.len(), 1, "batches keys never create tiers");
        let tier = rate.tiers[0].rate.standard;
        // Unpublished tier cache rates scale by the base ratio.
        close(tier.cache_read, 2e-7);
        close(tier.cache_write_5m, 2.5e-6);
        assert_eq!(tier.cache_write_1h, 4e-6);
        // Exactly at the threshold stays base; above it everything is tiered.
        let at = price(rate, &tokens(0, 200_000, 0, 0, 10), false);
        assert_eq!(at.applied.tier_threshold, None);
        let over = price(rate, &tokens(1, 200_000, 0, 0, 10), false);
        assert_eq!(over.applied.tier_threshold, Some(200_000));
        close(
            over.cost.total(),
            1.0 * 2e-6 + 200_000.0 * 2e-7 + 10.0 * 7.5e-6,
        );
        close(
            over.untiered_cost,
            1.0 * 1e-6 + 200_000.0 * 1e-7 + 10.0 * 5e-6,
        );
    }

    #[test]
    fn tiers_sorted_descending_and_highest_wins() {
        let t = table(json!({"m": {
            "input_cost_per_token": 1.0, "output_cost_per_token": 1.0,
            "input_cost_per_token_above_100k_tokens": 2.0,
            "input_cost_per_token_above_200k_tokens": 3.0
        }}));
        let rate = t.lookup("m").unwrap();
        assert_eq!(rate.tiers[0].threshold_tokens, 200_000);
        assert_eq!(rate.rates_at(false, 150_000).rates.input, 2.0);
        assert_eq!(rate.rates_at(false, 250_000).rates.input, 3.0);
        // Missing tier output falls back to base output.
        assert_eq!(rate.rates_at(false, 250_000).rates.output, 1.0);
    }

    #[test]
    fn fast_multiplier_and_priority() {
        let t = table(json!({
            "m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
                  "provider_specific_entry": {"fast": 2, "us": 1.1}},
            "p": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
                  "input_cost_per_token_priority": 3e-6, "output_cost_per_token_priority": 6e-6}
        }));
        let m = t.lookup("m").unwrap().rates_at(true, 10).rates;
        assert_eq!((m.input, m.output), (2e-6, 4e-6));
        let p = t.lookup("p").unwrap().rates_at(true, 10).rates;
        assert_eq!((p.input, p.output), (3e-6, 6e-6));
        // Priority cache rates scale by the standard ratio (cache == input here).
        assert_eq!(p.cache_read, 3e-6);
    }

    #[test]
    fn one_hour_cache_writes_use_1h_rate() {
        let t = table(
            json!({"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6,
            "cache_creation_input_token_cost": 1.25e-6, "cache_creation_input_token_cost_above_1hr": 2e-6}}),
        );
        let c = cost(
            &t.lookup("m").unwrap().base.standard,
            &tokens(0, 0, 1000, 500, 0),
        );
        close(c.cache_write, 1000.0 * 1.25e-6 + 500.0 * 2e-6);
    }

    #[test]
    fn aliases_prefer_vendor_and_drop_conflicts() {
        let t = table(json!({
            "vertex_ai/claude-x": {"input_cost_per_token": 9e-6, "output_cost_per_token": 9e-6},
            "anthropic/claude-x": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
            "openrouter/claude-y": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
            "azure/claude-y": {"input_cost_per_token": 3e-6, "output_cost_per_token": 2e-6},
            "a/claude-z": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6},
            "b/claude-z": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
                           "input_cost_per_token_priority": 5e-6, "output_cost_per_token_priority": 5e-6},
            "anthropic.claude-w": {"input_cost_per_token": 4e-6, "output_cost_per_token": 4e-6},
            "us.anthropic.claude-w": {"input_cost_per_token": 5e-6, "output_cost_per_token": 5e-6},
            "claude-v": {"input_cost_per_token": 1e-6, "output_cost_per_token": 1e-6},
            "anthropic/claude-v": {"input_cost_per_token": 7e-6, "output_cost_per_token": 7e-6}
        }));
        assert_eq!(t.lookup("claude-x").unwrap().base.standard.input, 1e-6);
        assert!(
            t.lookup("claude-y").is_none(),
            "reseller conflict is dropped"
        );
        let z = t.lookup("claude-z").unwrap();
        assert_eq!(
            z.base.fast.unwrap().input,
            5e-6,
            "missing speed fills from the other"
        );
        assert_eq!(t.lookup("claude-w").unwrap().base.standard.input, 4e-6);
        assert_eq!(
            t.lookup("claude-v").unwrap().base.standard.input,
            1e-6,
            "exact beats alias"
        );
    }

    #[test]
    fn lookup_normalizes_and_rejects_unpriceable() {
        let t = table(json!({
            "claude-opus-5-5": {"input_cost_per_token": 4e-6, "output_cost_per_token": 2e-5},
            "opus": {"input_cost_per_token": 1.0, "output_cost_per_token": 1.0}
        }));
        assert!(t.lookup(" Claude-Opus-5-5[1m] ").is_some());
        assert!(t.lookup("opus").is_none());
        assert!(t.lookup("<synthetic>").is_none());
        assert!(t.is_unlisted("claude-new-9"));
        assert!(!t.is_unlisted("<synthetic>"));
        assert!(!t.is_unlisted("claude-opus-5-5"));
    }
}
