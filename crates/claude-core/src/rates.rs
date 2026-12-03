//! LiteLLM `model_prices_and_context_window.json` loader. Records provenance
//! (`source`, `fetchedAt`, `sha256`) so cost reports are reproducible.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{fsutil, time};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_token: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_token: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_token_cost_above_1hr: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_token_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub litellm_provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RatesMeta {
    pub source: String,
    /// File mtime (RFC 3339 UTC) — when the snapshot was fetched to disk.
    pub fetched_at: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rates {
    pub meta: RatesMeta,
    pub models: BTreeMap<String, ModelRate>,
}

impl Rates {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading rates {}", path.display()))?;
        let fetched_at = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map(time::rfc3339)
            .unwrap_or_default();
        Self::from_bytes(&bytes, path.display().to_string(), fetched_at)
    }

    pub fn from_bytes(bytes: &[u8], source: String, fetched_at: String) -> Result<Self> {
        let root: Value = serde_json::from_slice(bytes).context("rates file is not valid JSON")?;
        let Value::Object(map) = root else {
            bail!("rates file must be a JSON object keyed by model name");
        };
        let models = map
            .into_iter()
            // LiteLLM ships a `sample_spec` documentation entry.
            .filter(|(k, _)| k != "sample_spec")
            .filter_map(|(k, v)| serde_json::from_value::<ModelRate>(v).ok().map(|r| (k, r)))
            .collect();
        Ok(Self {
            meta: RatesMeta {
                source,
                fetched_at,
                sha256: fsutil::sha256_hex(bytes),
            },
            models,
        })
    }

    /// Exact match, then the same name with a provider prefix stripped
    /// (`anthropic/claude-x` → `claude-x`) or added.
    pub fn get(&self, model: &str) -> Option<&ModelRate> {
        self.models
            .get(model)
            .or_else(|| self.models.get(&format!("anthropic/{model}")))
            .or_else(|| model.rsplit_once('/').and_then(|(_, m)| self.models.get(m)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "sample_spec": {"input_cost_per_token": "doc"},
        "claude-haiku-5-5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6,
            "cache_creation_input_token_cost": 1.25e-6, "cache_read_input_token_cost": 1e-7,
            "litellm_provider": "anthropic", "max_tokens": 8192},
        "anthropic/claude-opus-5-5": {"input_cost_per_token": 5e-6}
    }"#;

    #[test]
    fn loads_with_sha256_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rates.json");
        std::fs::write(&p, SAMPLE).unwrap();
        let r = Rates::load(&p).unwrap();
        assert_eq!(r.meta.sha256, fsutil::sha256_hex(SAMPLE.as_bytes()));
        assert_eq!(r.meta.source, p.display().to_string());
        assert!(r.meta.fetched_at.ends_with('Z'));
        assert_eq!(r.models.len(), 2);
        let h = r.get("claude-haiku-5-5").unwrap();
        assert_eq!(h.output_cost_per_token, Some(5e-6));
        assert!(r.get("claude-opus-5-5").is_some());
        assert!(r.get("nope").is_none());
    }

    #[test]
    fn rejects_non_object() {
        assert!(Rates::from_bytes(b"[]", "x".into(), String::new()).is_err());
    }
}
