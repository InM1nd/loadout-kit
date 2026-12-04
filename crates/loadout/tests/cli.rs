//! End-to-end tests of the `loadout` binary against a temp `$HOME` and a fake
//! `claude` on `PATH`. Nothing here touches the real home directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

struct Env {
    root: tempfile::TempDir,
}

const FAKE_CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/claude-calls.log"
if [ "$1" = "--version" ]; then
  printf '%s (Claude Code)\n' "${LOADOUT_TEST_CLAUDE_VERSION:-2.1.327}"
  exit 0
fi
for a in "$@"; do
  if [ "$a" = "-" ]; then
    while IFS= read -r line || [ -n "$line" ]; do printf 'stdin: %s\n' "$line" >> "$HOME/claude-calls.log"; done
  fi
done
if [ "$1" = "-p" ]; then
  printf '%s\n' '{"type":"system","subtype":"init","plugins":[{"name":"good"}],"skills":["mine"],"mcp_servers":[{"name":"ok-server","status":"connected"}]}'
  printf '%s\n' '{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":4,"cache_creation_input_tokens":1000,"cache_read_input_tokens":500,"output_tokens":1}}}'
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"num_turns":1}'
fi
exit 0
"#;

fn write(p: &Path, s: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap();
}

fn exec(p: &Path, s: &str) {
    write(p, s);
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Env {
    fn new() -> Self {
        let e = Self {
            root: tempfile::tempdir().unwrap(),
        };
        let h = e.home();
        exec(&e.bin().join("claude"), FAKE_CLAUDE);
        exec(&h.join("servers/ok-server"), "#!/bin/sh\nexit 0\n");
        write(
            &h.join("plugins/good/skills/s1/SKILL.md"),
            "---\nname: s1\ndescription: A plugin skill with a modest description\n---\nbody\n",
        );
        write(
            &h.join(".claude/skills/mine/SKILL.md"),
            "---\nname: mine\ndescription: my skill\n---\n",
        );
        write(&h.join(".claude/CLAUDE.md"), "Be terse.\n");
        e.json(
            ".claude/settings.json",
            json!({"theme": "dark", "enabledPlugins": {"good@mk": true}, "env": {"ENABLE_CLAUDEAI_MCP_SERVERS": "false"}}),
        );
        e.json(
            ".claude/plugins/installed_plugins.json",
            json!({"version": 2, "plugins": {"good@mk": [{"scope": "user", "installPath": h.join("plugins/good"), "version": "1.0.0"}]}}),
        );
        e.json(
            ".claude.json",
            json!({
                "mcpServers": {"ok-server": {"type": "stdio", "command": h.join("servers/ok-server"), "args": []}},
                "claudeAiMcpEverConnected": ["claude.ai Gmail"]
            }),
        );
        e
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn bin(&self) -> PathBuf {
        self.root.path().join("bin")
    }

    fn json(&self, rel: &str, v: Value) {
        write(
            &self.home().join(rel),
            &serde_json::to_string_pretty(&v).unwrap(),
        );
    }

    fn manifest(&self, body: &str) -> PathBuf {
        let p = self.root.path().join("loadout.toml");
        write(&p, body);
        p
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_loadout"))
            .args(args)
            .current_dir(self.root.path())
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.bin())
            .output()
            .unwrap()
    }

    fn run_with(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_loadout"))
            .args(args)
            .current_dir(self.root.path())
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.bin())
            .envs(vars.iter().copied())
            .output()
            .unwrap()
    }

    fn check_json(&self, extra: &[&str]) -> (i32, Value) {
        let mut args = vec!["check", "--json"];
        args.extend_from_slice(extra);
        let out = self.run(&args);
        let v: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), v)
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.home().join("claude-calls.log")).unwrap_or_default()
    }
}

const IN_SYNC: &str = r#"
[meta]
schema_version = 1

[budget]
max_always_on_tokens = 5000
warn_always_on_tokens = 4000

[claude]
claude_ai_connectors = "disabled"
skills = ["mine"]

[claude.plugins]
"good@mk" = true
"#;

fn with_server(manifest: &str, home: &Path) -> String {
    format!(
        "{manifest}\n[claude.mcp.ok-server]\ncommand = \"{}\"\n",
        home.join("servers/ok-server").display()
    )
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn check_json_ok_schema() {
    let e = Env::new();
    e.manifest(&with_server(IN_SYNC, &e.home()));
    let (code, v) = e.check_json(&[]);
    assert_eq!(v["status"], "ok", "{v:#}");
    assert_eq!(code, 0);
    assert_eq!(v["schemaVersion"], 1);
    assert_eq!(v["budgetTokens"], 5000);
    assert!(v["host"].is_null());
    assert!(v["estimatedAlwaysOnTokens"].as_u64().unwrap() > 0);
    for key in ["items", "drifts", "mcpHealth", "secretErrors"] {
        assert!(v[key].is_array(), "{key}");
    }
    let item = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "plugin")
        .unwrap();
    for key in [
        "provider",
        "kind",
        "name",
        "alwaysOnTokens",
        "source",
        "confidence",
        "status",
        "detail",
    ] {
        assert!(item.get(key).is_some(), "item.{key}");
    }
    assert_eq!(item["provider"], "claude");
    assert_eq!(item["source"], "static");
    assert_eq!(
        v["mcpHealth"][0],
        json!({"name": "ok-server", "status": "ok", "detail": "command is executable"})
    );
    let connector = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "claude_ai_connector")
        .unwrap();
    assert_eq!(connector["status"], "disabled");
}

#[test]
fn check_without_manifest_is_inventory_only() {
    let e = Env::new();
    let (code, v) = e.check_json(&[]);
    assert_eq!(code, 0);
    assert_eq!(v["status"], "ok");
    assert!(v["budgetTokens"].is_null());
}

#[test]
fn check_warn_and_over_budget() {
    let e = Env::new();
    let base = with_server(IN_SYNC, &e.home());
    e.manifest(&base.replace("warn_always_on_tokens = 4000", "warn_always_on_tokens = 1"));
    let (code, v) = e.check_json(&[]);
    assert_eq!((code, v["status"].as_str().unwrap()), (0, "warn"));

    e.manifest(&base.replace("max_always_on_tokens = 5000", "max_always_on_tokens = 1"));
    let (code, v) = e.check_json(&[]);
    assert_eq!((code, v["status"].as_str().unwrap()), (3, "over_budget"));
}

#[test]
fn check_drift_exits_2() {
    let e = Env::new();
    e.manifest(&with_server(IN_SYNC, &e.home()).replace(
        "\"good@mk\" = true",
        "\"good@mk\" = false\n\"absent@mk\" = true",
    ));
    let (code, v) = e.check_json(&[]);
    assert_eq!(v["status"], "drift");
    assert_eq!(code, 2);
    let kinds: Vec<&str> = v["drifts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["plugin_not_installed", "plugin_enabled"]);
    let d = &v["drifts"][1];
    assert_eq!(
        (
            d["name"].as_str(),
            d["expected"].as_str(),
            d["actual"].as_str()
        ),
        (Some("good@mk"), Some("disabled"), Some("enabled"))
    );
}

#[test]
fn check_secret_error_exits_1() {
    let e = Env::new();
    e.manifest(&format!(
        "{}env = {{ GITHUB_TOKEN = \"ghp_abcdefghijklmnopqrstuvwxyz0123\" }}\n",
        with_server(IN_SYNC, &e.home())
    ));
    let (code, v) = e.check_json(&[]);
    assert_eq!((code, v["status"].as_str().unwrap()), (1, "error"));
    assert_eq!(v["secretErrors"][0]["path"], "claude.mcp.ok-server.env");
    assert_eq!(v["secretErrors"][0]["key"], "GITHUB_TOKEN");
    assert!(
        v["secretErrors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("GitHub token")
    );
}

#[test]
fn check_hides_settings_credentials_and_remote_url_details() {
    let e = Env::new();
    e.json(
        ".claude/settings.json",
        json!({"env": {"API_KEY": "live-fixture", "LOG_LEVEL": "info"}}),
    );
    e.json(
        ".claude.json",
        json!({"mcpServers": {"live": {"type": "http", "url": "https://user-fixture@live.example:8443/path-fixture?access_token=query-fixture#fragment-fixture"}}}),
    );
    e.manifest(
        r#"
[claude.env]
API_KEY = "manifest-fixture"
LOG_LEVEL = "debug"

[claude.mcp.planned]
type = "http"
url = "https://planned.example/mcp?access_token=planned-fixture"
"#,
    );

    for args in [&["check"][..], &["check", "--json"]] {
        let out = e.run(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(!stdout(&out).contains("-fixture"));
    }
    let (_, report) = e.check_json(&[]);
    let errors = report["secretErrors"].as_array().unwrap();
    assert!(errors.iter().any(|error| error["key"] == "API_KEY"));
    assert!(errors.iter().any(|error| error["key"] == "url"));
    for host in ["https://live.example:8443", "https://planned.example"] {
        assert!(report["mcpHealth"].to_string().contains(host));
    }
    let drifts = report["drifts"].as_array().unwrap();
    for (name, expected, actual) in [
        ("API_KEY", "<redacted>", "<redacted>"),
        ("LOG_LEVEL", "debug", "info"),
    ] {
        let drift = drifts.iter().find(|drift| drift["name"] == name).unwrap();
        assert_eq!(drift["expected"], expected);
        assert_eq!(drift["actual"], actual);
    }
}

#[test]
fn check_broken_mcp_shebang_exits_1() {
    let e = Env::new();
    exec(
        &e.home().join("servers/node-server"),
        "#!/usr/bin/env node\nconsole.log(1)\n",
    );
    exec(&e.home().join("servers/noexec"), "#!/bin/sh\n");
    fs::set_permissions(
        e.home().join("servers/noexec"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    e.json(
        ".claude.json",
        json!({"mcpServers": {
            "node-server": {"command": e.home().join("servers/node-server")},
            "noexec": {"command": e.home().join("servers/noexec")},
            "missing": {"command": "no-such-mcp-binary"},
            "remote": {"type": "http", "url": "https://example.com/mcp"}
        }}),
    );
    let (code, v) = e.check_json(&[]);
    assert_eq!((code, v["status"].as_str().unwrap()), (1, "error"));
    let health: Vec<(String, String)> = v["mcpHealth"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["name"].as_str().unwrap().into(),
                h["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    let expected = [
        ("missing", "missing_binary"),
        ("node-server", "broken_shebang"),
        ("noexec", "not_executable"),
        ("remote", "http"),
    ];
    assert_eq!(
        health,
        expected.map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let node = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "node-server")
        .unwrap();
    assert_eq!(node["status"], "broken");
}

#[test]
fn check_text_output_and_bad_manifest() {
    let e = Env::new();
    e.manifest(&with_server(IN_SYNC, &e.home()));
    let out = e.run(&["check"]);
    assert!(out.status.success());
    assert!(stdout(&out).starts_with("loadout check: OK"));

    let out = e.run(&["check", "--manifest", "nope.toml"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("nope.toml"));

    e.manifest("[unknown]\n");
    let out = e.run(&["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("invalid loadout.toml"));
}

#[test]
fn plans_and_parse_errors_keep_detected_secrets_out_of_output() {
    let e = Env::new();
    e.manifest("[claude.env]\nAPI_KEY = \"plan-fixture\"\n");
    for args in [&["plan"][..], &["plan", "--json"]] {
        let out = e.run(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(stdout(&out).is_empty());
        assert!(stderr(&out).contains("API_KEY"));
        assert!(!stderr(&out).contains("plan-fixture"));
    }
    e.manifest("[claude.env]\nAPI_KEY = \"malformed-fixture\n");
    let out = e.run(&["check", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("invalid loadout.toml at line"));
    assert!(!stderr(&out).contains("malformed-fixture"));
    assert!(e.calls().is_empty());
}

#[test]
fn offline_health_reports_do_not_print_resolved_command_values() {
    let e = Env::new();
    e.manifest("[claude.mcp.local]\ncommand = \"${LOCAL_TOOL_PATH}\"\n");
    let out = e.run_with(
        &["check", "--json"],
        &[("LOCAL_TOOL_PATH", "private-path-fixture")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("command not found on PATH"));
    assert!(!stdout(&out).contains("private-path-fixture"));
    assert!(e.calls().is_empty());
}

#[test]
fn mcp_version_and_custom_profile_checks_happen_before_changes() {
    let e = Env::new();
    e.manifest("[claude.plugins]\n\"new@mk\" = true\n\n[claude.mcp.remote]\ntype = \"http\"\nurl = \"https://example.test/mcp\"\n");
    let before = fs::read(e.home().join(".claude/settings.json")).unwrap();
    let out = e.run_with(
        &["apply", "--yes"],
        &[("CLAUDE_CONFIG_DIR", "other-profile")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("custom CLAUDE_CONFIG_DIR"));
    assert!(e.calls().is_empty());

    let out = e.run_with(
        &["apply", "--yes"],
        &[("LOADOUT_TEST_CLAUDE_VERSION", "2.1.285")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("require Claude Code 2.1.327"));
    assert_eq!(e.calls(), "--version\n");
    assert_eq!(
        fs::read(e.home().join(".claude/settings.json")).unwrap(),
        before
    );
    assert!(!e.home().join(".local/share/loadout-kit/backups").exists());
}

#[test]
fn import_is_read_only_and_redacts() {
    let e = Env::new();
    e.json(
        ".claude.json",
        json!({"mcpServers": {
            "gh": {"type": "http", "url": "https://api.example.com/mcp", "headers": {"Authorization": "Bearer ghp_abcdefghijklmnopqrstuvwxyz0123"}},
            "db": {"command": "db-mcp", "env": {"DB_PASSWORD": "hunter2", "DB_HOST": "localhost"}}
        }}),
    );
    let before: Vec<Vec<u8>> = [".claude.json", ".claude/settings.json"]
        .iter()
        .map(|f| fs::read(e.home().join(f)).unwrap())
        .collect();
    let out = e.run(&["import", "--host", "devbox"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let toml = stdout(&out);
    assert!(
        !toml.contains("ghp_") && !toml.contains("hunter2"),
        "{toml}"
    );
    assert!(
        toml.contains("Authorization = \"Bearer ${GH_AUTHORIZATION}\""),
        "{toml}"
    );
    assert!(toml.contains("DB_PASSWORD = \"${DB_PASSWORD}\""));
    assert!(toml.contains("DB_HOST = \"localhost\""));
    assert!(toml.contains("[host.devbox.mcp.gh]"));
    let err = stderr(&out);
    assert!(
        err.contains("redacted literal secret mcp.gh.headers.Authorization -> ${GH_AUTHORIZATION}"),
        "{err}"
    );
    assert!(err.contains("mcp.db.env.DB_PASSWORD -> ${DB_PASSWORD}"));
    let after: Vec<Vec<u8>> = [".claude.json", ".claude/settings.json"]
        .iter()
        .map(|f| fs::read(e.home().join(f)).unwrap())
        .collect();
    assert_eq!(before, after);
    assert!(
        !e.root.path().join("loadout.toml").exists(),
        "import never writes the manifest"
    );

    // The proposal is a valid manifest that checks clean.
    let p = e.manifest(&toml);
    let (_, v) = e.check_json(&["--host", "devbox"]);
    assert_eq!(v["secretErrors"], json!([]));
    assert_eq!(v["drifts"], json!([]), "{v:#}");

    // With an existing manifest, import prints a unified diff and leaves it alone.
    let edited = toml.replace("\"good@mk\" = true", "\"good@mk\" = false");
    fs::write(&p, &edited).unwrap();
    let out = e.run(&["import", "--host", "devbox", "--diff"]);
    let diff = stdout(&out);
    assert!(
        diff.contains("-\"good@mk\" = false") && diff.contains("+\"good@mk\" = true"),
        "{diff}"
    );
    assert_eq!(fs::read_to_string(&p).unwrap(), edited);
}

#[test]
fn import_omits_settings_credentials_and_keeps_them_out_of_diff() {
    let e = Env::new();
    let project = e.home().join("project");
    e.json(
        ".claude/settings.json",
        json!({"env": {"API_KEY": "global-fixture", "LOG_LEVEL": "debug"}}),
    );
    e.json(
        "project/.claude/settings.local.json",
        json!({"env": {"DB_PASSWORD": "project-fixture", "PORT": "4000"}}),
    );
    e.json(
        ".claude.json",
        json!({"mcpServers": {"remote": {"type": "http", "url": "https://example.test/mcp?access_token=url-fixture"}}}),
    );
    let args = ["import", "--project", project.to_str().unwrap()];
    let assert_proposal = |out: Output| {
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(!stdout(&out).contains("-fixture"));
        assert!(!stderr(&out).contains("-fixture"));
        assert!(stderr(&out).contains("API_KEY"));
        assert!(stderr(&out).contains("DB_PASSWORD"));
        assert!(stdout(&out).contains("${REMOTE_URL}"));
        assert!(stdout(&out).contains("LOG_LEVEL = \"debug\""));
        assert!(stdout(&out).contains("PORT = \"4000\""));
    };
    assert_proposal(e.run(&args));
    let old = "[claude.env]\nAPI_KEY = \"old-fixture\"\n";
    let path = e.manifest(old);
    let out = e.run(&args);
    assert!(stderr(&out).contains("without a diff"));
    assert_proposal(out);
    assert_eq!(fs::read_to_string(path).unwrap(), old);
}

#[test]
fn plan_json_actions() {
    let e = Env::new();
    e.manifest(
        &with_server(IN_SYNC, &e.home())
            .replace(
                "claude_ai_connectors = \"disabled\"",
                "claude_ai_connectors = \"enabled\"",
            )
            .replace(
                "\"good@mk\" = true",
                "\"good@mk\" = false\n\"new@mk\" = true",
            ),
    );
    let out = e.run(&["plan", "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let actions: Vec<&str> = v["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        ["plugin_install", "plugin_disable", "settings_env_update"]
    );
    assert_eq!(
        v["actions"][2]["set"]["ENABLE_CLAUDEAI_MCP_SERVERS"],
        "true"
    );
    assert!(
        v["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("new Claude Code sessions"))
    );
    assert!(e.calls().is_empty(), "plan never runs claude");

    fs::remove_file(e.root.path().join("loadout.toml")).unwrap();
    let out = e.run(&["plan"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("loadout import"));
}

#[test]
fn apply_via_cli_then_revert() {
    let e = Env::new();
    let project = e.root.path().join("repo");
    fs::create_dir_all(&project).unwrap();
    e.manifest(&format!(
        r#"{}
[claude.plugins]
"good@mk" = false
"new@mk" = true

[claude.mcp.remote]
type = "http"
url = "https://example.com/mcp"
headers = {{ Authorization = "Bearer ${{REMOTE_TOKEN}}" }}

[project.repo]
path = "{}"

[project.repo.env]
REPO_FLAG = "on"
"#,
        IN_SYNC.split("[claude.plugins]").next().unwrap(),
        project.display()
    ));
    let claude_json_before = fs::read(e.home().join(".claude.json")).unwrap();

    let out = e.run(&["apply", "--project", "repo"]);
    assert!(!out.status.success(), "requires --yes");
    let out = e.run(&["apply", "--project", "repo", "--yes"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("REMOTE_TOKEN"),
        "missing env var refused: {}",
        stderr(&out)
    );
    let out = e.run_with(
        &["apply", "--project", "repo", "--dry-run"],
        &[("REMOTE_TOKEN", "tok-xyz")],
    );
    assert!(out.status.success());
    assert!(e.calls().is_empty(), "dry run runs nothing");

    let out = e.run_with(
        &["apply", "--project", "repo", "--yes"],
        &[("REMOTE_TOKEN", "tok-xyz")],
    );
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    let calls = e.calls();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "--version",
            "plugin install -s user -- new@mk",
            "plugin disable -s user -- good@mk",
            "mcp add-json -s user -- remote -",
            r#"stdin: {"type":"http","url":"https://example.com/mcp","headers":{"Authorization":"Bearer ${REMOTE_TOKEN}"}}"#,
        ]
    );
    assert_eq!(
        fs::read(e.home().join(".claude.json")).unwrap(),
        claude_json_before,
        "~/.claude.json untouched"
    );
    let local: Value = serde_json::from_str(
        &fs::read_to_string(project.join(".claude/settings.local.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(local["env"]["REPO_FLAG"], "on");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(e.home().join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["theme"], "dark", "unrelated settings preserved");

    let out = e.run(&["revert", "--list"]);
    assert!(stdout(&out).contains("applied"), "{}", stdout(&out));

    fs::remove_file(e.home().join("claude-calls.log")).unwrap();
    let out = e.run(&["revert"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        e.calls().lines().collect::<Vec<_>>(),
        [
            "mcp remove -s user -- remote",
            "plugin enable -s user -- good@mk",
            "plugin uninstall --keep-data -s user -- new@mk"
        ]
    );
    assert!(!project.join(".claude/settings.local.json").exists());
    assert!(stdout(&e.run(&["revert", "--list"])).contains("reverted"));
    assert_eq!(
        fs::read(e.home().join(".claude.json")).unwrap(),
        claude_json_before
    );
}

#[test]
fn probe_caches_and_check_merges() {
    let e = Env::new();
    let out = e.run(&["probe", "--json", "--baseline", "1200"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["turn1PrefixTokens"], 1504);
    assert_eq!(v["deltaTokens"], 304);
    assert_eq!(v["mcpServers"][0]["status"], "connected");
    assert!(e.calls().contains("-p Reply with just: ok --model haiku --max-turns 1 --verbose --output-format stream-json --no-session-persistence"));
    assert!(e.home().join(".cache/loadout-kit/probes.json").exists());

    let (_, v) = e.check_json(&[]);
    let probe = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "probe")
        .expect("probe item");
    assert_eq!(probe["source"], "probed");
    assert_eq!(probe["confidence"], "high");
    assert_eq!(v["estimatedAlwaysOnTokens"], 304);

    // Changing a component invalidates the cached probe.
    write(&e.home().join(".claude/CLAUDE.md"), "Be very terse.\n");
    let (_, v) = e.check_json(&[]);
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["kind"] != "probe")
    );
}
