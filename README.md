# loadout-kit

Declarative, budgeted Claude Code loadouts. Describe the plugins, skills, MCP
servers and settings you want in `loadout.toml`, then check them offline in CI,
measure their real token cost, and apply them through the official `claude` CLI
with backups and one-command revert.

```
loadout import  > loadout.toml   # propose a manifest from the live config (read-only)
loadout check                    # offline: budget, drift, MCP health, secret lint
loadout probe                    # one headless `claude -p` turn: exact Turn-1 prefix
loadout plan                     # what apply would do (manifest → machine)
loadout apply --yes              # do it via `claude plugin …` / `claude mcp …`
loadout revert                   # undo the last apply
```

## Install

```sh
cargo build --release
cp target/release/loadout ~/.local/bin/
```

## `loadout.toml`

```toml
[meta]
schema_version = 1

[budget]
max_always_on_tokens  = 8000   # check exits 3 (over_budget) above this
warn_always_on_tokens = 6000   # status "warn" above this

[claude]
claude_ai_connectors = "disabled"   # disabled | enabled | report_only
skills = ["adapt", "audit"]         # managed user skills in ~/.claude/skills/

[claude.plugins]                    # plugins are atomic: on or off
"caveman@caveman" = true
"vercel@claude-plugins-official" = false

[claude.env]                        # merged into settings.json "env"
MY_FLAG = "1"

[claude.mcp.github]
type = "http"
url = "https://api.githubcopilot.com/mcp/"
headers = { Authorization = "Bearer ${GITHUB_TOKEN}" }   # secrets MUST be ${VAR}

[claude.mcp]
old-server = false                  # ensure absent

[host.devbox]                       # merged onto [claude] with --host devbox
budget = { max_always_on_tokens = 12000 }
skills = ["adapt"]                  # lists replace; maps merge key-wise

[host.devbox.mcp.visual-qa]
command = "/home/me/.local/bin/node"
args = ["/home/me/.local/share/visual-qa-mcp/dist/index.js", "mcp"]

[project.web]                       # --project /srv/web (or --project web)
path = "~/code/web"                 # omit to match by directory name
claude_ai_connectors = "enabled"

[project.web.plugins]               # → <project>/.claude/settings.local.json
"frontend-design@claude-plugins-official" = true
```

Semantics:

- **Unidirectional.** The manifest is the source of truth; anything it does not
  mention is left alone and reported as `unmanaged`.
- **Overrides.** `[host.<name>]` (or `LOADOUT_HOST`) merges onto `[claude]`:
  maps (`plugins`, `mcp`, `env`) merge per key, `skills`, `budget` fields and
  `claude_ai_connectors` replace. `[project.<name>]` targets the project's
  `settings.local.json` and local-scope MCP servers.
- **claude.ai connectors** are read-only. loadout only toggles
  `env.ENABLE_CLAUDEAI_MCP_SERVERS` and reports individual connectors.
- `[codex]`, `[gemini]` and `[cursor]` are reserved: accepted, warned about,
  and ignored in v1. Any other unknown key is an error.

## Commands

### `check [--manifest P] [--host H] [--project P] [--json]`

It runs fully offline and makes no API calls. It estimates always-on tokens
(skill, agent and command frontmatter, `CLAUDE.md`, and `AGENTS.md` when
imported), compares the manifest with the live config, health-checks every MCP
server and lints the manifest for secrets.

- **MCP health:** the command must resolve on the non-interactive `PATH`, must
  be executable, and its `#!` interpreter must resolve, including
  `#!/usr/bin/env node`. Statuses are `ok`, `missing_binary`, `broken_shebang`,
  `not_executable` and `http` (not contacted).
- **Secret lint:** sensitive keys (`*TOKEN*`, `*KEY*`, `SECRET`, `AUTH`,
  `PASS*`, `COOKIE`, `BEARER`, …) need a `${VAR}` value. Raw secret shapes
  (`sk-…`, `ghp_…`, `github_pat_…`, `xox?-…`, `AKIA…`, JWTs, `Bearer <literal>`,
  `user:pass@` in URLs) are flagged in any MCP `env`, `headers`, `args` or `url`.
- **Probe merge:** if `probe` cached a result for the current component
  fingerprint, `check` adds a `probed` / `high` confidence item. When that
  result has a baseline, the budget uses its delta.

Exit codes: `0` for ok or warn, `1` for error (broken MCP, secret lint or a
runtime error), `2` for drift, `3` for over_budget.

`--json` schema (v1, additive changes only):

```jsonc
{
  "schemaVersion": 1,
  "host": "devbox", "project": "/abs/path" ,
  "budgetTokens": 8000, "warnTokens": 6000,
  "estimatedAlwaysOnTokens": 2901,
  "status": "ok | warn | over_budget | drift | error",
  "fingerprint": "<sha256 of active component versions>",
  "items": [{ "provider": "claude", "kind": "plugin|skill|memory|mcp|claude_ai_connector|probe",
              "name": "...", "alwaysOnTokens": 0, "source": "static|probed",
              "confidence": "low|medium|high", "status": "ok|disabled|unmanaged|drift|broken|...",
              "detail": "..." }],
  "drifts":       [{ "kind": "plugin_disabled", "name": "...", "expected": "...", "actual": "...", "scope": "user|local" }],
  "mcpHealth":    [{ "name": "...", "status": "ok|missing_binary|broken_shebang|not_executable|http", "detail": "..." }],
  "secretErrors": [{ "path": "claude.mcp.github.headers", "key": "Authorization", "message": "..." }],
  "warnings": []
}
```

### `probe [--model haiku] [--project P] [--baseline N | --set-baseline] [--json]`

Runs `claude -p "Reply with just: ok" --model <m> --max-turns 1 --verbose
--output-format stream-json --no-session-persistence`. It parses the Turn-1
prefix (`input + cache_creation + cache_read`) and reads the loaded plugins,
skills and MCP servers from the `init` event. The result is cached in
`~/.cache/loadout-kit/probes.json`, keyed by the fingerprint of every active
component version: plugin `version+gitCommitSha`, and the sha256 of each skill,
memory file and MCP spec. The delta is the prefix minus `--baseline`, or minus
the stored baseline. This is the only command that calls the API.

### `import [--host H] [--project P] [--diff]`

Reads the live config and prints a proposed `loadout.toml`. If the manifest
already exists, it prints a unified diff instead. It never writes anything.
Literal MCP secrets are rewritten to `${VAR}`, and each rewrite is listed on
stderr and in a header comment. With `--host`, user MCP servers go under
`[host.<name>.mcp]`, because their commands are machine-specific paths.

### `plan [--json]`

Prints the ordered, deterministic actions: `plugin_install`, `plugin_enable`,
`plugin_disable`, `mcp_remove`, `mcp_add_json`, `settings_env_update`,
`project_local_settings_write`. It also prints notes for missing skills,
claude.ai connectors and the need for a new session. `${VAR}` references stay
unexpanded.

### `apply [--dry-run] [--yes]` and `revert [--backup ID] [--list]`

- Refuses on secret lint errors or unset `${VAR}`s, and without `--yes`.
- Plugin and MCP changes run **only** through `claude plugin install|enable|disable`
  and `claude mcp add-json|remove`. Expanded MCP JSON is piped through stdin, so
  secrets never appear in `argv`. **`~/.claude.json` is never written.**
- Only `settings.json` (`env`) and `<project>/.claude/settings.local.json`
  (`enabledPlugins`, `env`) are written, atomically, and other keys are kept.
- Before any change, a backup goes to
  `~/.local/share/loadout-kit/backups/<UTC timestamp>/` (mode `0700`). It holds
  file copies plus a `backup.json` journal, updated after every step. The
  journal includes the specs of removed MCP servers, so revert can re-add them.
- `revert` reverses the recorded CLI actions in reverse order
  (`uninstall --keep-data`, `enable`↔`disable`, `mcp remove`, `mcp add-json`),
  then restores the files. A failed apply can be reverted the same way.

Changes take effect in **new** Claude Code sessions.

## Architecture

```
crates/
├── claude-core/          shared library (reused by the upcoming cost-forensics)
│   ├── paths.rs          ClaudePaths: every location, injectable (tests use TempDir)
│   ├── live.rs           read-only LiveConfig: settings, installed plugins, MCP, connectors, skills
│   ├── plugin.rs         plugin components: default dirs + plugin.json custom paths
│   ├── skill.rs          frontmatter parsing (honours disable-model-invocation)
│   ├── usage.rs          JSONL / stream-json usage: message.id dedup, Turn-1 prefix,
│   │                     5m/1h cache buckets, usage.iterations[] executor vs advisor_message
│   ├── rates.rs          LiteLLM price file loader with {source, fetchedAt, sha256}
│   └── fsutil.rs, time.rs, tokens.rs
└── loadout/              the `loadout` binary
    ├── manifest.rs       schema, validation, [host.*]/[project.*] resolution
    ├── secrets.rs        ${VAR} expansion, secret linter, import redaction
    ├── scan.rs           static always-on inventory + component fingerprint
    ├── health.rs         MCP healthcheck
    ├── drift.rs          desired vs live → one Change list (feeds check and plan)
    ├── check.rs, probe.rs, import.rs, plan.rs, apply.rs (apply + revert)
    ├── runner.rs         CommandRunner trait (SystemRunner, MockRunner)
    └── cli.rs            clap front-end
```

All side effects go through `Ctx { paths, runner, env }`. Unit tests use
`MockRunner`. The integration tests in `crates/loadout/tests/cli.rs` run the
real binary with a temporary `$HOME` and a fake `claude` script on `PATH`.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
