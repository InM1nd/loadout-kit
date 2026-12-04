//! `loadout.toml` schema and `[host.*]` / `[project.*]` override resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::secrets::{self, EnvLookup};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default)]
    pub meta: Meta,
    #[serde(default, skip_serializing_if = "Budget::is_empty")]
    pub budget: Budget,
    #[serde(default)]
    pub claude: ClaudeSection,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host: BTreeMap<String, HostOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project: BTreeMap<String, ProjectOverride>,
    // Reserved for future providers; accepted but ignored in v1.
    #[serde(default, skip_serializing)]
    pub codex: Option<toml::Value>,
    #[serde(default, skip_serializing)]
    pub gemini: Option<toml::Value>,
    #[serde(default, skip_serializing)]
    pub cursor: Option<toml::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    pub schema_version: u32,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_always_on_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_always_on_tokens: Option<u64>,
}

impl Budget {
    pub fn is_empty(&self) -> bool {
        self.max_always_on_tokens.is_none() && self.warn_always_on_tokens.is_none()
    }

    fn overlay(&mut self, o: &Budget) {
        if o.max_always_on_tokens.is_some() {
            self.max_always_on_tokens = o.max_always_on_tokens;
        }
        if o.warn_always_on_tokens.is_some() {
            self.warn_always_on_tokens = o.warn_always_on_tokens;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorMode {
    Disabled,
    Enabled,
    ReportOnly,
}

impl ConnectorMode {
    /// Expected `env.ENABLE_CLAUDEAI_MCP_SERVERS`, or `None` when not managed.
    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Disabled => Some("false"),
            Self::Enabled => Some("true"),
            Self::ReportOnly => None,
        }
    }
}

pub const CONNECTORS_ENV: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_ai_connectors: Option<ConnectorMode>,
    /// Managed user skills under `~/.claude/skills/`. `None` = unmanaged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<BTreeSet<String>>,
    /// `<plugin@marketplace> = true|false`. Plugins are atomic.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, bool>,
    /// `env` entries for `settings.json`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostOverride {
    #[serde(default, skip_serializing_if = "Budget::is_empty")]
    pub budget: Budget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_ai_connectors: Option<ConnectorMode>,
    /// Replaces the base skill set when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectOverride {
    /// Repo path (`~` allowed). Without it, the section matches by directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_ai_connectors: Option<ConnectorMode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp: BTreeMap<String, McpEntry>,
}

/// A server spec, or `false` to ensure the server is absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpEntry {
    Spec(McpSpec),
    Toggle(bool),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpType {
    #[default]
    Stdio,
    Http,
    Sse,
}

impl McpType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSpec {
    #[serde(rename = "type", default)]
    pub kind: McpType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl McpSpec {
    /// Parse a server entry from `~/.claude.json` / `.mcp.json`. Unknown keys
    /// (e.g. `oauth`) are dropped.
    pub fn from_live(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let strings = |k: &str| -> BTreeMap<String, String> {
            v.get(k)
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let kind = match s("type").as_deref() {
            Some("http") => McpType::Http,
            Some("sse") => McpType::Sse,
            Some(_) => McpType::Stdio,
            None if v.get("url").is_some() => McpType::Http,
            None => McpType::Stdio,
        };
        Self {
            kind,
            command: s("command"),
            args: v
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            url: s("url"),
            env: strings("env"),
            headers: strings("headers"),
        }
    }

    /// JSON for `claude mcp add-json`. With `lookup`, `${VAR}` references are
    /// expanded; an unset variable is an error.
    pub fn to_claude_json(&self, lookup: Option<&EnvLookup>) -> Result<Value> {
        let x = |s: &str| -> Result<String> {
            match lookup {
                Some(f) => secrets::expand(s, f),
                None => Ok(s.to_owned()),
            }
        };
        let xmap = |m: &BTreeMap<String, String>| -> Result<Map<String, Value>> {
            m.iter()
                .map(|(k, v)| Ok((k.clone(), Value::String(x(v)?))))
                .collect()
        };
        let mut o = Map::new();
        o.insert("type".into(), json!(self.kind.as_str()));
        if let Some(c) = &self.command {
            o.insert("command".into(), json!(x(c)?));
        }
        if self.kind == McpType::Stdio {
            let args: Result<Vec<String>> = self.args.iter().map(|a| x(a)).collect();
            o.insert("args".into(), json!(args?));
        }
        if let Some(u) = &self.url {
            o.insert("url".into(), json!(x(u)?));
        }
        if !self.env.is_empty() {
            o.insert("env".into(), Value::Object(xmap(&self.env)?));
        }
        if !self.headers.is_empty() {
            o.insert("headers".into(), Value::Object(xmap(&self.headers)?));
        }
        Ok(Value::Object(o))
    }

    /// Also accept expanded values stored by older loadout versions.
    /// Returns a human-readable mismatch reason.
    pub fn mismatch(&self, live: &Value, lookup: &EnvLookup) -> Option<String> {
        let other = McpSpec::from_live(live);
        let cmp = |want: &str, got: &str| -> bool {
            want == got || secrets::expand(want, lookup).map_or(true, |w| w == got)
        };
        if self.kind != other.kind {
            return Some(format!(
                "type {} != {}",
                self.kind.as_str(),
                other.kind.as_str()
            ));
        }
        let opt = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) => cmp(a, b),
            (None, None) => true,
            _ => false,
        };
        if !opt(&self.command, &other.command) {
            return Some("command differs".into());
        }
        if !opt(&self.url, &other.url) {
            return Some("url differs".into());
        }
        if self.args.len() != other.args.len()
            || !self.args.iter().zip(&other.args).all(|(a, b)| cmp(a, b))
        {
            return Some("args differ".into());
        }
        for (field, want, got) in [
            ("env", &self.env, &other.env),
            ("headers", &self.headers, &other.headers),
        ] {
            if want.keys().ne(got.keys()) {
                return Some(format!("{field} keys differ"));
            }
            if let Some(k) = want.iter().find(|(k, v)| !cmp(v, &got[*k])).map(|(k, _)| k) {
                return Some(format!("{field}.{k} differs"));
            }
        }
        None
    }
}

/// One scope of desired state (user-global, or one project's local settings).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layer {
    pub plugins: BTreeMap<String, bool>,
    pub env: BTreeMap<String, String>,
    pub mcp: BTreeMap<String, McpEntry>,
    pub connectors: Option<ConnectorMode>,
}

impl Layer {
    /// `env` plus the connector toggle, i.e. what the settings file should contain.
    pub fn expected_env(&self) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        if let Some(v) = self.connectors.and_then(ConnectorMode::env_value) {
            env.insert(CONNECTORS_ENV.into(), v.into());
        }
        env
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
            && self.env.is_empty()
            && self.mcp.is_empty()
            && self.connectors.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedProject {
    /// Matching `[project.<name>]` section, if any.
    pub name: Option<String>,
    pub path: PathBuf,
    pub layer: Layer,
}

/// Effective desired state for one host (+ optional project).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resolved {
    pub host: Option<String>,
    pub budget: Budget,
    pub skills: Option<BTreeSet<String>>,
    pub user: Layer,
    pub project: Option<ResolvedProject>,
    pub warnings: Vec<String>,
}

fn expand_tilde(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if p == "~" => home.to_path_buf(),
        None => PathBuf::from(p),
    }
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self> {
        let m: Manifest = toml::from_str(text).map_err(|error: toml::de::Error| {
            if let Some(span) = error.span() {
                let line = text
                    .as_bytes()
                    .iter()
                    .take(span.start)
                    .filter(|&&byte| byte == b'\n')
                    .count()
                    + 1;
                anyhow::anyhow!("invalid loadout.toml at line {line}")
            } else {
                anyhow::anyhow!("invalid loadout.toml")
            }
        })?;
        m.validate()?;
        Ok(m)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading manifest {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serializing manifest")
    }

    fn validate(&self) -> Result<()> {
        if self.meta.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported meta.schema_version {} (this loadout supports {SCHEMA_VERSION})",
                self.meta.schema_version
            );
        }
        let mut errors = Vec::new();
        let mut check = |prefix: &str,
                         plugins: &BTreeMap<String, bool>,
                         mcp: &BTreeMap<String, McpEntry>| {
            for id in plugins.keys() {
                if !id.contains('@') {
                    errors.push(format!(
                        "{prefix}.plugins: `{id}` must be `<plugin>@<marketplace>`"
                    ));
                }
            }
            for (name, entry) in mcp {
                match entry {
                    McpEntry::Toggle(true) => errors.push(format!(
                        "{prefix}.mcp.{name}: `true` is not a server spec; use a table or `false` to remove"
                    )),
                    McpEntry::Toggle(false) => {}
                    McpEntry::Spec(s) => match s.kind {
                        McpType::Stdio if s.command.is_none() => {
                            errors.push(format!("{prefix}.mcp.{name}: stdio server needs `command`"))
                        }
                        McpType::Http | McpType::Sse if s.url.is_none() => {
                            errors.push(format!("{prefix}.mcp.{name}: {} server needs `url`", s.kind.as_str()))
                        }
                        _ => {}
                    },
                }
            }
        };
        check("claude", &self.claude.plugins, &self.claude.mcp);
        for (h, o) in &self.host {
            check(&format!("host.{h}"), &o.plugins, &o.mcp);
        }
        for (p, o) in &self.project {
            check(&format!("project.{p}"), &o.plugins, &o.mcp);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("invalid loadout.toml:\n  {}", errors.join("\n  "))
        }
    }

    /// Find the `[project.*]` section for `arg` (a path, or a section name).
    fn find_project(&self, arg: &Path, home: &Path) -> (Option<String>, PathBuf) {
        if let Some(name) = arg.to_str()
            && let Some(o) = self.project.get(name)
            && let Some(p) = &o.path
        {
            return (Some(name.to_owned()), canonical(&expand_tilde(p, home)));
        }
        let target = canonical(arg);
        let by_path = self.project.iter().find(|(_, o)| {
            o.path
                .as_deref()
                .is_some_and(|p| canonical(&expand_tilde(p, home)) == target)
        });
        let by_name = || {
            let base = target.file_name()?.to_str()?;
            self.project
                .iter()
                .find(|(n, o)| o.path.is_none() && n.as_str() == base)
        };
        let name = by_path.or_else(by_name).map(|(n, _)| n.clone());
        (name, target)
    }

    /// Merge base `[claude]` + `[host.<host>]`, and pick the `[project.*]`
    /// layer. Maps merge key-wise; scalars and `skills` replace.
    pub fn resolve(&self, host: Option<&str>, project: Option<&Path>, home: &Path) -> Resolved {
        let mut r = Resolved {
            host: host.map(str::to_owned),
            budget: self.budget,
            skills: self.claude.skills.clone(),
            user: Layer {
                plugins: self.claude.plugins.clone(),
                env: self.claude.env.clone(),
                mcp: self.claude.mcp.clone(),
                connectors: self.claude.claude_ai_connectors,
            },
            ..Default::default()
        };
        for (name, v) in [
            ("codex", &self.codex),
            ("gemini", &self.gemini),
            ("cursor", &self.cursor),
        ] {
            if v.is_some() {
                r.warnings.push(format!(
                    "[{name}] is reserved and not supported in loadout v1; ignored"
                ));
            }
        }
        if let Some(h) = host {
            match self.host.get(h) {
                Some(o) => {
                    r.budget.overlay(&o.budget);
                    r.user.plugins.extend(o.plugins.clone());
                    r.user.env.extend(o.env.clone());
                    r.user.mcp.extend(o.mcp.clone());
                    if o.claude_ai_connectors.is_some() {
                        r.user.connectors = o.claude_ai_connectors;
                    }
                    if o.skills.is_some() {
                        r.skills = o.skills.clone();
                    }
                }
                None if !self.host.is_empty() => r.warnings.push(format!(
                    "no [host.{h}] section in manifest; using base [claude] only"
                )),
                None => {}
            }
        }
        r.project = project.map(|arg| {
            let (name, path) = self.find_project(arg, home);
            let layer = name
                .as_ref()
                .and_then(|n| self.project.get(n))
                .map(|o| Layer {
                    plugins: o.plugins.clone(),
                    env: o.env.clone(),
                    mcp: o.mcp.clone(),
                    connectors: o.claude_ai_connectors,
                })
                .unwrap_or_default();
            ResolvedProject { name, path, layer }
        });
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[meta]
schema_version = 1

[budget]
max_always_on_tokens = 20000
warn_always_on_tokens = 15000

[claude]
claude_ai_connectors = "disabled"
skills = ["adapt", "audit"]

[claude.plugins]
"caveman@caveman" = true
"vercel@claude-plugins-official" = false

[claude.env]
FOO = "bar"

[claude.mcp.github]
type = "http"
url = "https://api.githubcopilot.com/mcp/"
headers = { Authorization = "Bearer ${GITHUB_TOKEN}" }

[claude.mcp.old]
type = "stdio"
command = "old-server"

[host.devbox]
skills = ["adapt"]
budget = { max_always_on_tokens = 30000 }

[host.devbox.plugins]
"vercel@claude-plugins-official" = true

[host.devbox.mcp]
old = false
visual-qa = { command = "/usr/bin/node", args = ["/opt/vqa/index.js", "mcp"] }

[project.web]
path = "/srv/web"
claude_ai_connectors = "enabled"

[project.web.plugins]
"frontend-design@claude-plugins-official" = true

[project.api.env]
DEBUG = "1"
"#;

    #[test]
    fn parses_full_schema() {
        let m = Manifest::parse(SAMPLE).unwrap();
        assert_eq!(m.budget.max_always_on_tokens, Some(20000));
        assert_eq!(m.claude.claude_ai_connectors, Some(ConnectorMode::Disabled));
        assert_eq!(m.claude.plugins.len(), 2);
        assert!(matches!(m.claude.mcp["github"], McpEntry::Spec(ref s) if s.kind == McpType::Http));
        assert_eq!(m.host["devbox"].mcp["old"], McpEntry::Toggle(false));
    }

    #[test]
    fn base_only_without_host() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let r = m.resolve(None, None, Path::new("/h"));
        assert_eq!(r.budget.max_always_on_tokens, Some(20000));
        assert!(!r.user.plugins["vercel@claude-plugins-official"]);
        assert_eq!(r.skills.unwrap().len(), 2);
        assert!(r.project.is_none());
        assert_eq!(r.user.expected_env()[CONNECTORS_ENV], "false");
    }

    #[test]
    fn host_override_merges_onto_base() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let r = m.resolve(Some("devbox"), None, Path::new("/h"));
        assert_eq!(r.budget.max_always_on_tokens, Some(30000));
        assert_eq!(r.budget.warn_always_on_tokens, Some(15000));
        assert!(r.user.plugins["vercel@claude-plugins-official"]);
        assert!(r.user.plugins["caveman@caveman"]);
        assert_eq!(r.user.mcp["old"], McpEntry::Toggle(false));
        assert!(r.user.mcp.contains_key("visual-qa"));
        assert!(r.user.mcp.contains_key("github"));
        assert_eq!(
            r.skills.unwrap().into_iter().collect::<Vec<_>>(),
            vec!["adapt"]
        );
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn unknown_host_warns() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let r = m.resolve(Some("laptop"), None, Path::new("/h"));
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.budget.max_always_on_tokens, Some(20000));
    }

    #[test]
    fn project_override_by_path_name_and_unmatched() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let home = Path::new("/h");
        let r = m.resolve(None, Some(Path::new("/srv/web")), home);
        let p = r.project.unwrap();
        assert_eq!(p.name.as_deref(), Some("web"));
        assert_eq!(p.layer.connectors, Some(ConnectorMode::Enabled));
        assert_eq!(p.layer.expected_env()[CONNECTORS_ENV], "true");

        let r = m.resolve(None, Some(Path::new("web")), home);
        assert_eq!(r.project.unwrap().path, PathBuf::from("/srv/web"));

        let r = m.resolve(None, Some(Path::new("/code/api")), home);
        let p = r.project.unwrap();
        assert_eq!(p.name.as_deref(), Some("api"));
        assert_eq!(p.layer.env["DEBUG"], "1");

        let r = m.resolve(None, Some(Path::new("/code/other")), home);
        let p = r.project.unwrap();
        assert!(p.name.is_none());
        assert!(p.layer.is_empty());
    }

    #[test]
    fn reserved_providers_warn_unknown_keys_fail() {
        let m = Manifest::parse("[codex]\nfoo = 1\n").unwrap();
        assert_eq!(m.resolve(None, None, Path::new("/h")).warnings.len(), 1);
        assert!(Manifest::parse("[bogus]\nx = 1\n").is_err());
        assert!(Manifest::parse("[claude]\nplugin = {}\n").is_err());
    }

    #[test]
    fn validation_errors() {
        assert!(Manifest::parse("[meta]\nschema_version = 2\n").is_err());
        assert!(Manifest::parse("[claude.plugins]\nnoat = true\n").is_err());
        assert!(Manifest::parse("[claude.mcp]\nx = true\n").is_err());
        assert!(Manifest::parse("[claude.mcp.x]\ntype = \"http\"\n").is_err());
        assert!(Manifest::parse("[claude.mcp.x]\ntype = \"stdio\"\n").is_err());
        assert!(Manifest::parse("[claude]\nclaude_ai_connectors = \"maybe\"\n").is_err());
    }

    #[test]
    fn toml_roundtrip() {
        let m = Manifest::parse(SAMPLE).unwrap();
        let again = Manifest::parse(&m.to_toml().unwrap()).unwrap();
        assert_eq!(m, again);
    }

    #[test]
    fn mcp_json_expansion_and_mismatch() {
        let spec = McpSpec {
            kind: McpType::Stdio,
            command: Some("srv".into()),
            args: vec!["--x".into()],
            env: [("TOKEN".to_string(), "${MY_TOKEN}".to_string())].into(),
            ..Default::default()
        };
        let set = |k: &str| (k == "MY_TOKEN").then(|| "s3cr3t".to_string());
        let unset = |_: &str| None;
        let j = spec.to_claude_json(Some(&set)).unwrap();
        assert_eq!(j["env"]["TOKEN"], "s3cr3t");
        assert!(spec.to_claude_json(Some(&unset)).is_err());
        let with_reference = spec.to_claude_json(None).unwrap();
        assert_eq!(with_reference["env"]["TOKEN"], "${MY_TOKEN}");
        assert_eq!(spec.mismatch(&with_reference, &set), None);

        let live =
            json!({"type": "stdio", "command": "srv", "args": ["--x"], "env": {"TOKEN": "s3cr3t"}});
        assert_eq!(spec.mismatch(&live, &set), None);
        assert_eq!(spec.mismatch(&live, &unset), None);
        let other =
            json!({"type": "stdio", "command": "srv", "args": ["--x"], "env": {"TOKEN": "nope"}});
        assert_eq!(
            spec.mismatch(&other, &set).as_deref(),
            Some("env.TOKEN differs")
        );
        let other = json!({"command": "srv2", "args": ["--x"], "env": {"TOKEN": "x"}});
        assert_eq!(
            spec.mismatch(&other, &unset).as_deref(),
            Some("command differs")
        );
    }
}
