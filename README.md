# loadout-kit

Two Claude Code tools on one shared core:

- **`loadout`**: declarative, budgeted Claude Code loadouts. Describe the
  plugins, skills, MCP servers and settings you want in `loadout.toml`, then
  check them offline in CI, measure their real token cost, and apply them
  through the official `claude` CLI with backups and one-command revert.
- **`cost-forensics`**: explains where session money went (cache cliffs,
  advisor share, static prefix tax, context-tier jumps, keepalive ROI) and
  which habits would have saved it, as honest `$min..$max` ranges. See
  [cost-forensics](#cost-forensics).

```
loadout import  > loadout.toml   # propose a manifest from the live config (read-only)
loadout check                    # offline: budget, drift, MCP health, secret lint
loadout probe                    # one headless `claude -p` turn: exact Turn-1 prefix
loadout plan                     # what apply would do (manifest → machine)
loadout apply --yes              # do it via `claude plugin …` / `claude mcp …`
loadout revert                   # undo the last apply
```

## Install

Build with Rust 1.88 or later on macOS or Linux, including WSL.

```sh
cargo build --locked --release
cp target/release/loadout target/release/cost-forensics ~/.local/bin/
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

`probe` runs one real Claude Code turn and consumes Claude usage. It runs with
your active Claude Code configuration, which may start plugins, run hooks, and
connect to MCP servers. Use `check` for an offline estimate.

Runs `claude -p "Reply with just: ok" --model <m> --max-turns 1 --verbose
--output-format stream-json --no-session-persistence`. It parses the Turn-1
prefix (`input + cache_creation + cache_read`) and reads the loaded plugins,
skills and MCP servers from the `init` event. The result is cached in
`~/.cache/loadout-kit/probes.json`, keyed by the fingerprint of every active
component version: plugin `version+gitCommitSha`, and the sha256 of each skill,
memory file and MCP spec. The delta is the prefix minus `--baseline`, or minus
the stored baseline.

### `import [--host H] [--project P] [--diff]`

Reads the live config and prints a proposed `loadout.toml`. If the manifest
already exists, it prints a unified diff for a valid manifest without detected
secrets. Otherwise it prints the full proposal. It never writes anything.
Literal MCP secrets are rewritten to `${VAR}`, and each rewrite is listed on
stderr and in a header comment. Suspected secrets in settings `env` are omitted.
Keep those variables in your external environment or an unmanaged Claude Code
configuration. The settings `env` sections are written verbatim.
With `--host`, user MCP servers go under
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
  and `claude mcp add-json|remove`. MCP changes require Claude Code 2.1.327 or
  later. Loadout passes MCP JSON via stdin with `${VAR}` references intact for
  Claude Code to resolve at runtime. Claude Code manages `~/.claude.json`.
- Loadout uses the default Claude Code profile. It refuses to run when
  `CLAUDE_CONFIG_DIR` points to a different profile.
- Only `settings.json` (`env`) and `<project>/.claude/settings.local.json`
  (`enabledPlugins`, `env`) are written, atomically, and other keys are kept.
- `apply` and `revert` refuse symbolic links at settings file paths before
  making changes. Settings written by loadout and backup files use mode `0600`.
- Before any change, a backup goes to
  `~/.local/share/loadout-kit/backups/<UTC timestamp>/` (mode `0700`). It holds
  file copies plus a `backup.json` journal, updated after every step. The
  journal includes the specs of removed MCP servers, so revert can re-add them.
- `revert` reverses the recorded CLI actions in reverse order
  (`uninstall --keep-data`, `enable`↔`disable`, `mcp remove`, `mcp add-json`),
  then restores the files. If a rollback command fails, retrying resumes from
  that command. Claude Code does not restore OAuth logins for removed servers.

Changes take effect in **new** Claude Code sessions.

## cost-forensics

```
cost-forensics analyze [--path <jsonl|project-dir|projects-root>] [--since 7d|12h|30|2026-12-01]
                       [--rates <litellm.json>] [--json] [--top N]
cost-forensics session <session.jsonl> [--rates <file>] [--json] [--top N]
```

It is read-only. It reads `~/.claude/projects/<project>/<session>.jsonl` plus
`<session>/subagents/agent-*.jsonl`. Without `--path` it analyzes sessions
active in the last 7 days. `session` adds a per-turn table.

- **Parsing.** Streamed assistant entries are folded per `message.id:requestId`,
  taking the max of each token channel, so they are never double-counted. The
  cache-write TTL is **observed per turn** from
  `usage.cache_creation.ephemeral_{5m,1h}_input_tokens`. A legacy entry without
  that breakdown counts as 5m, the API default. The top-level `usage` is the
  executor's. `usage.iterations[]` entries of type `advisor_message` are billed
  separately at their own `model`'s rates. Entries of type `message` are the
  executor's individual API calls: each is priced on its own (context tiers
  apply per call, never to the summed roll-up), context metrics use the
  largest single call's prompt, and the top-level 5m/1h split is rebuilt from
  them because the API keeps only the first iteration's split.
- **Pricing** is a port of Tandem's `usagePricing.ts`:
  - context tiers (`*_above_<N>k_tokens`) bill every token of a request above
    the threshold;
  - a missing 1h cache-write rate falls back to the 5m rate, and missing cache
    rates fall back to input pricing;
  - `speed: "fast"` uses the `provider_specific_entry.fast` multiplier or the
    `_priority` rates;
  - bare-name aliases prefer the vendor (`anthropic/…`) over resellers;
  - flex and batch rates are ignored.
- **Rates.** `--rates` takes a LiteLLM `model_prices_and_context_window.json`.
  Without it, Tandem's cache (`~/.t3-jcode/userdata/usage-model-rates.json` or
  `~/.t3/userdata/…`) is used if present. Otherwise the report is token-only,
  with `rates.source = "none"` and a warning. No price table is built in.

Detectors, ranked by `$`:

| kind | what it measures |
|------|------------------|
| `cache_cliff` | gap since the previous turn exceeded the thread's observed TTL and ≥50% of the previous context was rewritten; wasted = rewrite × (write − read rate) |
| `advisor_share` | advisor `$` and tokens, which executor-only totals miss |
| `static_prefix_tax` | Turn-1 prefix × later turns, in `$` and as a share of all cache reads |
| `context_tier_jump` | surcharge of turns priced at a context tier versus base rates |
| `cache_keepalive` | tiny cache-read-only turns spaced 50–100% of the TTL apart; their cost versus the cold rewrites they avoided |

Recommendations (`fresh_thread_after_cliff`, `fresh_thread_before_tier`) never
give a point estimate. Each one is evaluated at every bound: handoff size
`K` ∈ {8k, 25k} × advisor {off, on}. It reports `savingsUsdMin..Max`,
`savingsPctMin..Max` and its `assumptions`. If the sign flips across bounds, the
status is `inconclusive` with the reason. If it never saves money, it is omitted.

`--json` schema (v1, additive changes only):

```jsonc
{
  "schemaVersion": 1,
  "rates": { "source": "/path | none", "fetchedAt": "RFC 3339", "sha256": "…" },
  "summary": { "sessionsAnalyzed": 0, "totalTurns": 0, "totalCostUsd": 0, "executorCostUsd": 0,
               "advisorCostUsd": 0, "cacheHitRate": 0.98, "avgTurn1PrefixTokens": 0,
               "executorTokens": {…}, "advisorTokens": {…} },
  "causes": [{ "kind": "cache_cliff|advisor_share|static_prefix_tax|context_tier_jump|cache_keepalive",
               "title": "…", "costUsd": 0, "shareOfTotalPct": 0, "occurrences": 0, "evidence": [{…}] }],
  "recommendations": [{ "kind": "…", "status": "actionable|inconclusive", "summary": "…",
                        "savingsUsdMin": 0, "savingsUsdMax": 0, "savingsPctMin": 0, "savingsPctMax": 0,
                        "assumptions": { "observedTtl": "5m|1h|5m+1h", "handoffTokensRange": [8000, 25000],
                                         "advisorIncluded": [false, true] },
                        "reason": "…" }],
  "warnings": [],
  "turns": [{…}]   // `session` only
}
```

`$` values are rounded to whole microdollars. `fixtures/golden/` holds a
sanitized transcript with a subagent, `rates.json` and `expected.json`.
`expected.json` is generated by an independent Python oracle,
`fixtures/golden/reference.py`. Tests in both crates assert microdollar parity
with it.

## Architecture

```
crates/
├── claude-core/          shared library
│   ├── paths.rs          ClaudePaths: every location, injectable (tests use TempDir)
│   ├── live.rs           read-only LiveConfig: settings, installed plugins, MCP, connectors, skills
│   ├── plugin.rs         plugin components: default dirs + plugin.json custom paths
│   ├── skill.rs          frontmatter parsing (honours disable-model-invocation)
│   ├── usage.rs          JSONL / stream-json usage: message.id dedup, Turn-1 prefix,
│   │                     5m/1h cache buckets, usage.iterations[] executor vs advisor_message
│   ├── transcript.rs     session discovery (main + subagents), dedup, per-turn TTL, advisor calls
│   ├── pricing.rs        Tandem-faithful LiteLLM pricing: tiers, 1h→5m fallback, fast, vendor aliases
│   ├── rates.rs          rates loader (LiteLLM or Tandem cache) with {source, fetchedAt, sha256}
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
└── cost-forensics/       the `cost-forensics` binary
    ├── analyze.rs        pricing per turn, detectors, bounded counterfactuals, JSON report
    ├── render.rs         human output
    └── cli.rs            analyze / session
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
