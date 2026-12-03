//! LiteLLM `model_prices_and_context_window.json` loader. Records provenance
//! (`source`, `fetchedAt`, `sha256`) so cost reports are reproducible.
//!
//! Accepts either the raw LiteLLM document or Tandem's rates cache
//! (`{"fetchedAtMs": …, "document": {…}}`).

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::pricing::{ModelRate, RateTable};
use crate::{fsutil, time};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RatesMeta {
    /// File path, or `"none"` when no rates were available.
    pub source: String,
    /// RFC 3339 UTC: Tandem's `fetchedAtMs`, else the file mtime.
    pub fetched_at: String,
    pub sha256: String,
}

impl RatesMeta {
    pub fn none() -> Self {
        Self {
            source: "none".into(),
            fetched_at: String::new(),
            sha256: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rates {
    pub meta: RatesMeta,
    pub table: RateTable,
}

impl Rates {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading rates {}", path.display()))?;
        let mtime = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map(time::rfc3339)
            .unwrap_or_default();
        Self::from_bytes(&bytes, path.display().to_string(), mtime)
    }

    pub fn from_bytes(bytes: &[u8], source: String, fetched_at: String) -> Result<Self> {
        let root: Value = serde_json::from_slice(bytes).context("rates file is not valid JSON")?;
        if !root.is_object() {
            bail!("rates file must be a JSON object keyed by model name");
        }
        let (document, fetched_at) = match (root.get("document"), root.get("fetchedAtMs")) {
            (Some(doc), Some(ms)) if doc.is_object() => {
                let at = ms
                    .as_u64()
                    .map(|ms| time::rfc3339(UNIX_EPOCH + Duration::from_millis(ms)))
                    .unwrap_or(fetched_at);
                (doc, at)
            }
            _ => (&root, fetched_at),
        };
        let table = RateTable::from_document(document);
        if table.is_empty() {
            bail!("rates file has no model with input and output prices");
        }
        Ok(Self {
            meta: RatesMeta {
                source,
                fetched_at,
                sha256: fsutil::sha256_hex(bytes),
            },
            table,
        })
    }

    pub fn get(&self, model: &str) -> Option<&ModelRate> {
        self.table.lookup(model)
    }
}

/// Tandem's cached LiteLLM snapshots (`<stateDir>/usage-model-rates.json`),
/// newest-build first. Only paths that exist are returned.
pub fn tandem_cache_candidates(home: &Path) -> Vec<PathBuf> {
    [".t3-jcode", ".t3"]
        .iter()
        .map(|d| home.join(d).join("userdata").join("usage-model-rates.json"))
        .filter(|p| p.is_file())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "sample_spec": {"input_cost_per_token": "doc"},
        "claude-haiku-5-5": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6,
            "cache_creation_input_token_cost": 1.25e-6, "cache_read_input_token_cost": 1e-7,
            "litellm_provider": "anthropic", "max_tokens": 8192},
        "anthropic/claude-opus-5-5": {"input_cost_per_token": 5e-6, "output_cost_per_token": 2.5e-5}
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
        let h = r.get("claude-haiku-5-5").unwrap();
        assert_eq!(h.base.standard.output, 5e-6);
        assert!(r.get("claude-opus-5-5").is_some());
        assert!(r.get("nope").is_none());
    }

    #[test]
    fn reads_tandem_cache_wrapper() {
        let wrapped = format!(r#"{{"fetchedAtMs": 1796309400000, "document": {SAMPLE}}}"#);
        let r = Rates::from_bytes(wrapped.as_bytes(), "t".into(), "mtime".into()).unwrap();
        assert_eq!(r.meta.fetched_at, "2026-12-03T14:50:00Z");
        assert!(r.get("claude-haiku-5-5").is_some());
    }

    #[test]
    fn rejects_non_object_and_empty() {
        assert!(Rates::from_bytes(b"[]", "x".into(), String::new()).is_err());
        assert!(Rates::from_bytes(b"{}", "x".into(), String::new()).is_err());
    }

    #[test]
    fn finds_tandem_cache() {
        let home = tempfile::tempdir().unwrap();
        assert!(tandem_cache_candidates(home.path()).is_empty());
        let p = home.path().join(".t3/userdata/usage-model-rates.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "{}").unwrap();
        assert_eq!(tandem_cache_candidates(home.path()), vec![p]);
    }
}
