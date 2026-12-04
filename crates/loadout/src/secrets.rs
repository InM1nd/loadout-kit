//! `${ENV_VAR}` references, the secret-literal linter, and import redaction.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::manifest::{Manifest, McpEntry, McpSpec};

/// Environment variable lookup used for `${VAR}` expansion.
pub type EnvLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// Names referenced as `${NAME}` in `s`.
pub fn env_refs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let Some(j) = after.find('}') else { break };
        let name = &after[..j];
        if is_var_name(name) {
            out.push(name.to_owned());
        }
        rest = &after[j + 1..];
    }
    out
}

fn is_var_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Replace every `${NAME}` with its value; an unset variable is an error.
pub fn expand(s: &str, lookup: &EnvLookup) -> Result<String> {
    let mut out = s.to_owned();
    for name in env_refs(s) {
        let Some(v) = lookup(&name) else {
            bail!("environment variable `{name}` is not set");
        };
        out = out.replace(&format!("${{{name}}}"), &v);
    }
    Ok(out)
}

/// `s` with all `${NAME}` references removed — the literal part.
fn strip_refs(s: &str) -> String {
    env_refs(s)
        .iter()
        .fold(s.to_owned(), |acc, n| acc.replace(&format!("${{{n}}}"), ""))
}

const SENSITIVE_SEGMENTS: &[&str] = &[
    "TOKEN",
    "KEY",
    "SECRET",
    "AUTH",
    "AUTHORIZATION",
    "PASS",
    "PASSWORD",
    "PASSWD",
    "COOKIE",
    "BEARER",
    "CREDENTIAL",
    "CREDENTIALS",
    "APIKEY",
];
const SENSITIVE_SUFFIXES: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "APIKEY"];

/// Does an env/header key name suggest a secret? Matched per `_`/`-` segment
/// so `PLAYWRIGHT_BROWSERS_PATH` is fine but `X-Api-Key` is not.
pub fn is_sensitive_key(key: &str) -> bool {
    key.to_ascii_uppercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|seg| {
            SENSITIVE_SEGMENTS.contains(&seg)
                || SENSITIVE_SUFFIXES
                    .iter()
                    .any(|s| seg.len() > s.len() && seg.ends_with(s))
        })
}

fn is_jwt(t: &str) -> bool {
    let parts: Vec<&str> = t.split('.').collect();
    parts.len() == 3
        && t.starts_with("eyJ")
        && parts.iter().all(|p| {
            p.len() >= 8
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// Classify a single token as a known raw-secret shape.
fn secret_kind(t: &str) -> Option<&'static str> {
    const PREFIXES: &[(&str, usize, &str)] = &[
        ("sk-", 20, "API key (sk-…)"),
        ("ghp_", 20, "GitHub token"),
        ("gho_", 20, "GitHub token"),
        ("ghu_", 20, "GitHub token"),
        ("ghs_", 20, "GitHub token"),
        ("ghr_", 20, "GitHub token"),
        ("github_pat_", 20, "GitHub token"),
        ("glpat-", 20, "GitLab token"),
        ("xoxb-", 15, "Slack token"),
        ("xoxp-", 15, "Slack token"),
        ("xoxa-", 15, "Slack token"),
        ("AIza", 35, "Google API key"),
    ];
    for (prefix, min_len, kind) in PREFIXES {
        if t.starts_with(prefix) && t.len() >= *min_len {
            return Some(kind);
        }
    }
    if t.len() == 20
        && t.starts_with("AKIA")
        && t[4..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Some("AWS access key");
    }
    if is_jwt(t) {
        return Some("JWT");
    }
    None
}

fn tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| c.is_whitespace() || matches!(c, '=' | ',' | '"' | '\'' | '&' | '?' | ';'))
        .filter(|t| !t.is_empty())
}

/// Does the literal part of `s` contain a raw secret? Returns its kind.
pub fn looks_like_secret(s: &str) -> Option<&'static str> {
    let lit = strip_refs(s);
    if let Some(k) = tokens(&lit).find_map(secret_kind) {
        return Some(k);
    }
    let lower = lit.to_ascii_lowercase();
    if let Some(i) = lower.find("bearer ")
        && !lit[i + 7..].trim().is_empty()
    {
        return Some("literal Bearer token");
    }
    if let Some(i) = lit.find("://")
        && let Some(auth) = lit[i + 3..].split('/').next()
        && let Some((credentials, _)) = auth.split_once('@')
        && let Some((username, password)) = credentials.split_once(':')
        && !(username.is_empty() && password.is_empty())
    {
        return Some("credentials in URL");
    }
    None
}

pub fn settings_env_secret(key: &str, value: &str) -> Option<&'static str> {
    url_secret(value).or_else(|| {
        (is_sensitive_key(key) && !value.trim().is_empty()).then_some("sensitive variable name")
    })
}

fn url_secret(value: &str) -> Option<&'static str> {
    if let Ok(url) = url::Url::parse(&strip_refs(value)) {
        if !url.username().is_empty() || url.password().is_some_and(|p| !p.is_empty()) {
            return Some("credentials in URL");
        }
        if url.query_pairs().any(|(key, value)| {
            looks_like_secret(&value).is_some()
                || (is_sensitive_key(&key) && !value.trim().is_empty())
        }) {
            return Some("credentials in URL query");
        }
    }
    looks_like_secret(value)
}

/// Literal value for a sensitive key, ignoring an auth scheme prefix and refs.
fn sensitive_literal(value: &str) -> bool {
    let lit = strip_refs(value);
    let lit = lit.trim();
    let rest = ["Bearer", "Basic", "Token", "token", "bearer"]
        .iter()
        .find_map(|s| lit.strip_prefix(s))
        .unwrap_or(lit);
    !rest.trim().is_empty()
}

fn sensitive_flag(flag: &str) -> bool {
    flag.strip_prefix("--").is_some_and(is_sensitive_key)
}

fn argument_secret(args: &[String], index: usize) -> Option<&'static str> {
    let arg = &args[index];
    let assigned = arg
        .split_once('=')
        .is_some_and(|(flag, value)| sensitive_flag(flag) && sensitive_literal(value));
    let follows_flag = !arg.starts_with("--")
        && index.checked_sub(1).is_some_and(|prev| {
            !args[prev].contains('=') && sensitive_flag(&args[prev]) && sensitive_literal(arg)
        });
    if assigned || follows_flag {
        return Some("literal value for a sensitive argument");
    }
    looks_like_secret(arg)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretError {
    /// TOML path of the table, e.g. `claude.mcp.github.headers`.
    pub path: String,
    pub key: String,
    pub message: String,
}

fn lint_spec(prefix: &str, spec: &McpSpec, out: &mut Vec<SecretError>) {
    let mut push = |path: String, key: &str, message: String| {
        out.push(SecretError {
            path,
            key: key.to_owned(),
            message,
        })
    };
    for (field, map) in [("env", &spec.env), ("headers", &spec.headers)] {
        for (k, v) in map {
            let path = format!("{prefix}.{field}");
            if let Some(kind) = looks_like_secret(v) {
                push(
                    path,
                    k,
                    format!("value looks like a raw secret ({kind}); use \"${{ENV_VAR}}\""),
                );
            } else if is_sensitive_key(k) && sensitive_literal(v) {
                push(
                    path,
                    k,
                    "sensitive key must reference an environment variable as \"${ENV_VAR}\"".into(),
                );
            }
        }
    }
    for i in 0..spec.args.len() {
        if let Some(kind) = argument_secret(&spec.args, i) {
            push(
                prefix.to_owned(),
                &format!("args[{i}]"),
                format!("argument looks like a raw secret ({kind}); use \"${{ENV_VAR}}\""),
            );
        }
    }
    for (key, kind) in [
        ("url", spec.url.as_deref().and_then(url_secret)),
        (
            "command",
            spec.command.as_deref().and_then(looks_like_secret),
        ),
    ] {
        if let Some(kind) = kind {
            push(
                prefix.to_owned(),
                key,
                format!("{key} contains a raw secret ({kind}); use \"${{ENV_VAR}}\""),
            );
        }
    }
}

fn lint_layer(
    prefix: &str,
    mcp: &BTreeMap<String, McpEntry>,
    env: &BTreeMap<String, String>,
    out: &mut Vec<SecretError>,
) {
    for (name, entry) in mcp {
        if let McpEntry::Spec(s) = entry {
            lint_spec(&format!("{prefix}.mcp.{name}"), s, out);
        }
    }
    // settings.json env is written verbatim and cannot resolve ${VAR}.
    for (k, v) in env {
        if let Some(kind) = settings_env_secret(k, v) {
            out.push(SecretError {
                path: format!("{prefix}.env"),
                key: k.clone(),
                message: format!(
                    "value may contain a secret ({kind}); keep this variable outside loadout.toml"
                ),
            });
        }
    }
}

/// Lint every MCP spec and env table in the manifest (base, hosts, projects).
pub fn lint(m: &Manifest) -> Vec<SecretError> {
    let mut out = Vec::new();
    lint_layer("claude", &m.claude.mcp, &m.claude.env, &mut out);
    for (h, o) in &m.host {
        lint_layer(&format!("host.{h}"), &o.mcp, &o.env, &mut out);
    }
    for (p, o) in &m.project {
        lint_layer(&format!("project.{p}"), &o.mcp, &o.env, &mut out);
    }
    out
}

/// Every `${VAR}` referenced by MCP specs in these entries.
pub fn required_vars<'a>(entries: impl IntoIterator<Item = &'a McpEntry>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for e in entries {
        if let McpEntry::Spec(s) = e {
            let all = s
                .command
                .iter()
                .chain(&s.args)
                .chain(&s.url)
                .chain(s.env.values())
                .chain(s.headers.values());
            out.extend(all.flat_map(|v| env_refs(v)));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Redaction {
    pub server: String,
    pub field: String,
    pub key: String,
    pub var: String,
}

pub fn var_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = if c.is_ascii_alphanumeric() {
            c.to_ascii_uppercase()
        } else {
            '_'
        };
        if !(c == '_' && out.ends_with('_')) {
            out.push(c);
        }
    }
    let out = out.trim_matches('_').to_owned();
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{out}")
    } else {
        out
    }
}

/// Replace secret-looking tokens inside `s` with `${var}`.
fn redact_tokens(s: &str, var: &str) -> String {
    let mut out = s.to_owned();
    for t in tokens(s).filter(|t| secret_kind(t).is_some()) {
        out = out.replace(t, &format!("${{{var}}}"));
    }
    if out == s {
        // Bearer literal / URL credentials: replace the whole value.
        return format!("${{{var}}}");
    }
    out
}

/// Rewrite literal secrets in a live MCP spec to `${VAR}` references.
pub fn redact_spec(server: &str, spec: &mut McpSpec) -> Vec<Redaction> {
    let mut out = Vec::new();
    for (k, v) in spec.env.iter_mut() {
        if looks_like_secret(v).is_some() || (is_sensitive_key(k) && sensitive_literal(v)) {
            let var = var_name(k);
            *v = format!("${{{var}}}");
            out.push(Redaction {
                server: server.into(),
                field: "env".into(),
                key: k.clone(),
                var,
            });
        }
    }
    for (k, v) in spec.headers.iter_mut() {
        if looks_like_secret(v).is_some() || (is_sensitive_key(k) && sensitive_literal(v)) {
            let var = var_name(&format!("{server}_{k}"));
            let scheme = ["Bearer ", "Basic ", "Token "]
                .into_iter()
                .find(|s| v.starts_with(s));
            *v = format!("{}${{{var}}}", scheme.unwrap_or(""));
            out.push(Redaction {
                server: server.into(),
                field: "headers".into(),
                key: k.clone(),
                var,
            });
        }
    }
    for i in 0..spec.args.len() {
        if argument_secret(&spec.args, i).is_some() {
            let var = var_name(&format!("{server}_ARG{i}"));
            let arg = &mut spec.args[i];
            *arg = match arg.split_once('=') {
                Some((flag, _)) if sensitive_flag(flag) => format!("{flag}=${{{var}}}"),
                _ => redact_tokens(arg, &var),
            };
            out.push(Redaction {
                server: server.into(),
                field: "args".into(),
                key: format!("args[{i}]"),
                var,
            });
        }
    }
    if let Some(u) = spec.url.as_mut()
        && url_secret(u).is_some()
    {
        let var = var_name(&format!("{server}_URL"));
        *u = format!("${{{var}}}");
        out.push(Redaction {
            server: server.into(),
            field: "url".into(),
            key: "url".into(),
            var,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_refs_and_expand() {
        assert_eq!(env_refs("Bearer ${A} ${B_2} ${} ${1X}"), vec!["A", "B_2"]);
        let f = |k: &str| (k == "A").then(|| "x".to_string());
        assert_eq!(expand("a=${A}", &f).unwrap(), "a=x");
        assert!(expand("${MISSING}", &f).is_err());
    }

    #[test]
    fn sensitive_keys() {
        for k in [
            "GITHUB_TOKEN",
            "Authorization",
            "X-Api-Key",
            "API_KEY",
            "DB_PASSWORD",
            "Cookie",
            "CLIENT_SECRET",
            "ACCESSTOKEN",
            "AUTH",
        ] {
            assert!(is_sensitive_key(k), "{k}");
        }
        for k in [
            "PLAYWRIGHT_BROWSERS_PATH",
            "NODE_ENV",
            "KEYBOARD",
            "LOG_LEVEL",
            "PORT",
        ] {
            assert!(!is_sensitive_key(k), "{k}");
        }
    }

    #[test]
    fn secret_patterns() {
        assert!(looks_like_secret("sk-ant-api03-abcdefghijklmnopqrstuvwxyz").is_some());
        assert!(looks_like_secret("ghp_abcdefghijklmnopqrstuvwxyz0123").is_some());
        assert!(looks_like_secret("--token=ghp_abcdefghijklmnopqrstuvwxyz0123").is_some());
        assert!(looks_like_secret("Bearer abc123").is_some());
        let jwt = [
            "eyJhbGciOiJIUzI1NiJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "exampleSignature",
        ]
        .join(".");
        assert!(looks_like_secret(&jwt).is_some());
        assert!(looks_like_secret("AKIAIOSFODNN7EXAMPLE").is_some());
        assert!(looks_like_secret("https://user:pw@example.com/x").is_some());
        assert!(looks_like_secret("Bearer ${GITHUB_TOKEN}").is_none());
        assert!(looks_like_secret("${GITHUB_TOKEN}").is_none());
        assert!(looks_like_secret("/home/me/.cache/ms-playwright").is_none());
        assert!(looks_like_secret("true").is_none());
        assert!(looks_like_secret("sk-short").is_none());
    }

    fn manifest(toml: &str) -> Manifest {
        Manifest::parse(toml).unwrap()
    }

    #[test]
    fn linter_flags_literals_and_allows_refs() {
        let m = manifest(
            r#"
[claude.mcp.gh]
type = "http"
url = "https://x/mcp"
headers = { Authorization = "Bearer ${GH}", "X-Api-Key" = "plain-literal" }

[claude.mcp.local]
command = "srv"
args = ["--key", "sk-abcdefghijklmnopqrstuvwxyz"]
env = { PLAYWRIGHT_BROWSERS_PATH = "/home/me/pw", DEBUG = "true", GITHUB_TOKEN = "${GITHUB_TOKEN}", OTHER = "ghp_abcdefghijklmnopqrstuvwxyz0123" }

[host.box.mcp.db]
command = "db"
env = { DB_PASSWORD = "hunter2" }

[project.p.env]
OPENAI = "sk-abcdefghijklmnopqrstuvwxyz"
"#,
        );
        let errs = lint(&m);
        let keys: Vec<(&str, &str)> = errs
            .iter()
            .map(|e| (e.path.as_str(), e.key.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("claude.mcp.gh.headers", "X-Api-Key"),
                ("claude.mcp.local.env", "OTHER"),
                ("claude.mcp.local", "args[1]"),
                ("host.box.mcp.db.env", "DB_PASSWORD"),
                ("project.p.env", "OPENAI"),
            ]
        );
    }

    #[test]
    fn clean_manifest_has_no_errors() {
        let m = manifest(
            "[claude.mcp.x]\ncommand = \"x\"\nenv = { API_KEY = \"${API_KEY}\", EMPTY_TOKEN = \"\" }\n",
        );
        assert!(lint(&m).is_empty());
    }

    #[test]
    fn mcp_arguments_detect_named_credentials() {
        let mut spec = McpSpec {
            args: [
                "--api-key=sample-value",
                "--password",
                "sample-value",
                "--token=${TOKEN}",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..Default::default()
        };
        let mut errors = Vec::new();
        lint_spec("claude.mcp.server", &spec, &mut errors);
        assert_eq!(
            errors
                .iter()
                .map(|error| error.key.as_str())
                .collect::<Vec<_>>(),
            ["args[0]", "args[2]"]
        );
        redact_spec("server", &mut spec);
        assert_eq!(
            spec.args,
            [
                "--api-key=${SERVER_ARG0}",
                "--password",
                "${SERVER_ARG2}",
                "--token=${TOKEN}"
            ]
        );
        errors.clear();
        lint_spec("claude.mcp.server", &spec, &mut errors);
        assert!(errors.is_empty());
    }

    #[test]
    fn settings_env_flags_sensitive_names_without_known_shapes() {
        let m = manifest(
            "[claude.env]\nAPI_KEY = \"abc123\"\nDB_PASSWORD = \"hunter2\"\nPUBLIC_VALUE = \"ok\"\n",
        );
        let errs = lint(&m);
        let keys: Vec<&str> = errs.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["API_KEY", "DB_PASSWORD"]);
    }

    #[test]
    fn required_vars_collects_refs() {
        let m = manifest(
            "[claude.mcp.x]\ncommand = \"x\"\nargs = [\"${A}\"]\nenv = { K = \"${B}\" }\n[claude.mcp.y]\ntype = \"http\"\nurl = \"https://h/${C}\"\n",
        );
        let vars = required_vars(m.claude.mcp.values());
        assert_eq!(vars.into_iter().collect::<Vec<_>>(), vec!["A", "B", "C"]);
    }

    #[test]
    fn redaction_rewrites_secrets_only() {
        let mut spec = McpSpec {
            command: Some("srv".into()),
            args: vec![
                "--token=ghp_abcdefghijklmnopqrstuvwxyz0123".into(),
                "--verbose".into(),
            ],
            url: None,
            env: [
                (
                    "GITHUB_TOKEN".to_string(),
                    "ghp_abcdefghijklmnopqrstuvwxyz0123".to_string(),
                ),
                (
                    "PLAYWRIGHT_BROWSERS_PATH".to_string(),
                    "/home/me/pw".to_string(),
                ),
                ("API_KEY".to_string(), "${API_KEY}".to_string()),
            ]
            .into(),
            headers: [("Authorization".to_string(), "Bearer abc123".to_string())].into(),
            ..Default::default()
        };
        let r = redact_spec("my-server", &mut spec);
        assert_eq!(r.len(), 3);
        assert_eq!(spec.env["GITHUB_TOKEN"], "${GITHUB_TOKEN}");
        assert_eq!(spec.env["PLAYWRIGHT_BROWSERS_PATH"], "/home/me/pw");
        assert_eq!(spec.env["API_KEY"], "${API_KEY}");
        assert_eq!(
            spec.headers["Authorization"],
            "Bearer ${MY_SERVER_AUTHORIZATION}"
        );
        assert_eq!(spec.args[0], "--token=${MY_SERVER_ARG0}");
        assert_eq!(spec.args[1], "--verbose");
        // Redacted output passes the linter.
        let mut m = Manifest::default();
        m.claude
            .mcp
            .insert("my-server".into(), McpEntry::Spec(spec));
        assert!(lint(&m).is_empty());
    }
}
