//! `loadout apply` / `loadout revert`.
//!
//! Plugin and MCP changes go exclusively through the official `claude` CLI;
//! `~/.claude.json` is never written. Only `settings.json` (`env`) and
//! `<project>/.claude/settings.local.json` are written, atomically, after a
//! timestamped backup.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use claude_core::live::LiveConfig;
use claude_core::paths::project_settings_local;
use claude_core::{ClaudePaths, fsutil, time};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ctx::Ctx;
use crate::manifest::{Manifest, McpEntry, Resolved};
use crate::plan::{self, Action, Plan};
use crate::runner::Cmd;
use crate::secrets::{self, EnvLookup};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileBackup {
    pub original: PathBuf,
    /// File name inside the backup dir; `None` when the original did not exist.
    pub stored: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Executed {
    pub action: Action,
    /// Live MCP spec captured before `mcp_remove`, so revert can re-add it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub id: String,
    pub created_at: String,
    /// `in_progress` | `applied` | `failed` | `reverted`
    pub status: String,
    pub host: Option<String>,
    pub project: Option<String>,
    pub files: Vec<FileBackup>,
    pub executed: Vec<Executed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_at: Option<String>,
}

const RECORD: &str = "backup.json";

impl BackupRecord {
    fn save(&self, dir: &Path) -> Result<()> {
        fsutil::write_json_atomic(&dir.join(RECORD), &serde_json::to_value(self)?)
    }
}

pub struct ApplyOptions {
    pub dry_run: bool,
    pub yes: bool,
}

#[derive(Debug, PartialEq)]
pub enum ApplyOutcome {
    Noop,
    DryRun(Plan),
    Applied { backup_id: String, actions: usize },
}

/// Refuse when the manifest has secret literals or references unset vars.
pub fn preflight(ctx: &Ctx, m: &Manifest, r: &Resolved) -> Result<()> {
    let errs = secrets::lint(m);
    if !errs.is_empty() {
        let lines: Vec<String> = errs
            .iter()
            .map(|e| format!("{}.{}: {}", e.path, e.key, e.message))
            .collect();
        bail!(
            "refusing to apply: secret lint errors in loadout.toml:\n  {}",
            lines.join("\n  ")
        );
    }
    let project_mcp = r.project.iter().flat_map(|p| p.layer.mcp.values());
    let entries: Vec<&McpEntry> = r.user.mcp.values().chain(project_mcp).collect();
    let missing: Vec<String> = secrets::required_vars(entries)
        .into_iter()
        .filter(|v| ctx.lookup(v).is_none())
        .collect();
    if !missing.is_empty() {
        bail!(
            "refusing to apply: required environment variables are not set: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

fn new_backup_dir(paths: &ClaudePaths) -> Result<(String, PathBuf)> {
    let root = paths.backups_dir();
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let base = time::compact(std::time::SystemTime::now());
    let mut id = base.clone();
    let mut n = 1;
    while root.join(&id).exists() {
        n += 1;
        id = format!("{base}-{n}");
    }
    let dir = root.join(&id);
    fs::create_dir(&dir)?;
    // Backups may hold MCP specs with secrets: owner-only.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok((id, dir))
}

fn snapshot(dir: &Path, files: &[PathBuf]) -> Result<Vec<FileBackup>> {
    files
        .iter()
        .enumerate()
        .map(|(i, original)| {
            let stored = if original.exists() {
                let name = format!(
                    "file-{i}-{}",
                    original.file_name().unwrap_or_default().to_string_lossy()
                );
                fs::copy(original, dir.join(&name))
                    .with_context(|| format!("backing up {}", original.display()))?;
                Some(name)
            } else {
                None
            };
            Ok(FileBackup {
                original: original.clone(),
                stored,
            })
        })
        .collect()
}

fn scoped(args: &[&str], scope: &str, project: &Option<PathBuf>) -> Cmd {
    let mut v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    v.extend(["-s".into(), scope.into()]);
    Cmd::claude(v).cwd(project.clone())
}

fn merge_settings(path: &Path, f: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
    let mut root = fsutil::read_json(path)?.unwrap_or_else(|| Value::Object(Map::new()));
    let obj = root
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?;
    f(obj);
    fsutil::write_json_atomic(path, &root)
}

fn merge_into<V: Clone + Into<Value>>(
    obj: &mut Map<String, Value>,
    key: &str,
    entries: &std::collections::BTreeMap<String, V>,
) {
    if entries.is_empty() {
        return;
    }
    let slot = obj.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    let m = slot.as_object_mut().expect("object");
    for (k, v) in entries {
        m.insert(k.clone(), v.clone().into());
    }
}

fn run_cli(ctx: &Ctx, cmd: &Cmd) -> Result<()> {
    let out = ctx.runner.run(cmd)?;
    if !out.success() {
        bail!(
            "`{}` failed (exit {}): {}",
            cmd.display(),
            out.code,
            out.stderr.trim()
        );
    }
    Ok(())
}

fn execute(ctx: &Ctx, action: &Action, live: &LiveConfig) -> Result<Option<Value>> {
    let lookup = |k: &str| ctx.lookup(k);
    match action {
        Action::PluginInstall {
            plugin,
            scope,
            project,
        } => run_cli(ctx, &scoped(&["plugin", "install", plugin], scope, project))?,
        Action::PluginEnable {
            plugin,
            scope,
            project,
        } => run_cli(ctx, &scoped(&["plugin", "enable", plugin], scope, project))?,
        Action::PluginDisable {
            plugin,
            scope,
            project,
        } => run_cli(ctx, &scoped(&["plugin", "disable", plugin], scope, project))?,
        Action::McpAddJson {
            name,
            scope,
            project,
            spec,
        } => {
            let expanded = expand_value(spec, &lookup)?;
            // JSON goes through stdin so expanded secrets never appear in argv.
            let cmd = scoped(&["mcp", "add-json"], scope, project);
            let mut cmd = Cmd {
                args: [cmd.args, vec![name.clone(), "-".into()]].concat(),
                ..cmd
            };
            cmd = cmd.stdin(serde_json::to_string(&expanded)?);
            run_cli(ctx, &cmd)?;
        }
        Action::McpRemove {
            name,
            scope,
            project,
        } => {
            let previous = match scope.as_str() {
                "user" => live.user_mcp.get(name).cloned(),
                _ => live
                    .project
                    .as_ref()
                    .and_then(|p| p.local_mcp.get(name).cloned()),
            };
            run_cli(ctx, &scoped(&["mcp", "remove", name], scope, project))?;
            return Ok(previous);
        }
        Action::SettingsEnvUpdate { path, set } => {
            merge_settings(path, |o| merge_into(o, "env", set))?
        }
        Action::ProjectLocalSettingsWrite {
            path,
            enabled_plugins,
            env,
        } => merge_settings(path, |o| {
            merge_into(o, "enabledPlugins", enabled_plugins);
            merge_into(o, "env", env);
        })?,
    }
    Ok(None)
}

fn expand_value(v: &Value, lookup: &EnvLookup) -> Result<Value> {
    Ok(match v {
        Value::String(s) => Value::String(secrets::expand(s, lookup)?),
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|x| expand_value(x, lookup))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| Ok((k.clone(), expand_value(x, lookup)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

pub fn apply(
    ctx: &Ctx,
    m: &Manifest,
    r: &Resolved,
    opts: &ApplyOptions,
    out: &mut dyn Write,
) -> Result<ApplyOutcome> {
    preflight(ctx, m, r)?;
    let project = r.project.as_ref().map(|p| p.path.clone());
    let live = LiveConfig::load(&ctx.paths, project.as_deref())?;
    let plan = plan::build(r, &live, &ctx.paths, &|k| ctx.lookup(k));
    if plan.actions.is_empty() {
        writeln!(
            out,
            "loadout apply: nothing to do — machine matches manifest"
        )?;
        return Ok(ApplyOutcome::Noop);
    }
    if opts.dry_run {
        write!(out, "{}", plan::render_text(&plan))?;
        writeln!(out, "(dry run: nothing changed)")?;
        return Ok(ApplyOutcome::DryRun(plan));
    }
    if !opts.yes {
        write!(out, "{}", plan::render_text(&plan))?;
        bail!("refusing to apply without --yes (review the plan above, or use --dry-run)");
    }

    let (id, dir) = new_backup_dir(&ctx.paths)?;
    // `claude plugin enable/disable` also edits settings.json, so it is always snapshotted.
    let mut files = vec![ctx.paths.settings.clone()];
    if let Some(p) = &project {
        files.push(project_settings_local(p));
    }
    let mut record = BackupRecord {
        id: id.clone(),
        created_at: time::now_rfc3339(),
        status: "in_progress".into(),
        host: r.host.clone(),
        project: project.as_ref().map(|p| p.display().to_string()),
        files: snapshot(&dir, &files)?,
        executed: Vec::new(),
        reverted_at: None,
    };
    record.save(&dir)?;
    writeln!(out, "backup {id} saved to {}", dir.display())?;

    for action in &plan.actions {
        writeln!(out, "→ {}", action.describe())?;
        match execute(ctx, action, &live) {
            Ok(previous) => {
                record.executed.push(Executed {
                    action: action.clone(),
                    previous,
                });
                record.save(&dir)?;
            }
            Err(e) => {
                record.status = "failed".into();
                record.save(&dir)?;
                return Err(e.context(format!(
                    "apply stopped; undo completed steps with `loadout revert --backup {id}`"
                )));
            }
        }
    }
    record.status = "applied".into();
    record.save(&dir)?;
    writeln!(
        out,
        "applied {} action(s). {}",
        plan.actions.len(),
        plan::SESSION_NOTE
    )?;
    Ok(ApplyOutcome::Applied {
        backup_id: id,
        actions: plan.actions.len(),
    })
}

pub fn list_backups(paths: &ClaudePaths) -> Result<Vec<BackupRecord>> {
    let Ok(entries) = fs::read_dir(paths.backups_dir()) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<BackupRecord> = entries
        .flatten()
        .filter_map(|e| fsutil::read_json(&e.path().join(RECORD)).ok().flatten())
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn inverse(ex: &Executed) -> Option<Cmd> {
    Some(match &ex.action {
        Action::PluginInstall {
            plugin,
            scope,
            project,
        } => scoped(
            &["plugin", "uninstall", plugin, "--keep-data"],
            scope,
            project,
        ),
        Action::PluginEnable {
            plugin,
            scope,
            project,
        } => scoped(&["plugin", "disable", plugin], scope, project),
        Action::PluginDisable {
            plugin,
            scope,
            project,
        } => scoped(&["plugin", "enable", plugin], scope, project),
        Action::McpAddJson {
            name,
            scope,
            project,
            ..
        } => scoped(&["mcp", "remove", name], scope, project),
        Action::McpRemove {
            name,
            scope,
            project,
        } => {
            let prev = ex.previous.as_ref()?;
            let cmd = scoped(&["mcp", "add-json"], scope, project);
            Cmd {
                args: [cmd.args, vec![name.clone(), "-".into()]].concat(),
                ..cmd
            }
            .stdin(prev.to_string())
        }
        Action::SettingsEnvUpdate { .. } | Action::ProjectLocalSettingsWrite { .. } => return None,
    })
}

/// Undo a backup: reverse CLI actions (best effort), then restore files.
pub fn revert(ctx: &Ctx, id: Option<&str>, out: &mut dyn Write) -> Result<String> {
    let backups = list_backups(&ctx.paths)?;
    let mut record = match id {
        Some(id) => backups
            .into_iter()
            .find(|b| b.id == id)
            .with_context(|| format!("no backup `{id}`"))?,
        None => backups
            .into_iter()
            .rev()
            .find(|b| b.reverted_at.is_none())
            .context("no backups to revert")?,
    };
    if record.reverted_at.is_some() {
        bail!(
            "backup {} was already reverted at {}",
            record.id,
            record.reverted_at.as_deref().unwrap_or("?")
        );
    }
    let dir = ctx.paths.backups_dir().join(&record.id);
    let mut failures = Vec::new();
    for ex in record.executed.iter().rev() {
        let Some(cmd) = inverse(ex) else { continue };
        writeln!(out, "← {}", cmd.display())?;
        if let Err(e) = run_cli(ctx, &cmd) {
            failures.push(format!("{e:#}"));
        }
    }
    for f in &record.files {
        match &f.stored {
            Some(name) => fsutil::write_atomic(&f.original, &fs::read(dir.join(name))?)?,
            None if f.original.exists() => fs::remove_file(&f.original)?,
            None => {}
        }
        writeln!(out, "restored {}", f.original.display())?;
    }
    record.status = "reverted".into();
    record.reverted_at = Some(time::now_rfc3339());
    record.save(&dir)?;
    if !failures.is_empty() {
        bail!(
            "files restored, but some CLI reversals failed:\n  {}",
            failures.join("\n  ")
        );
    }
    writeln!(out, "reverted {}. {}", record.id, plan::SESSION_NOTE)?;
    Ok(record.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CmdOutput, MockRunner};
    use serde_json::json;
    use std::collections::BTreeMap;

    struct Fixture {
        home: tempfile::TempDir,
        project: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let f = Self {
                home: tempfile::tempdir().unwrap(),
                project: tempfile::tempdir().unwrap(),
            };
            let p = f.paths();
            let w = |path: &Path, v: Value| {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
            };
            w(
                &p.settings,
                json!({"theme": "auto", "enabledPlugins": {"on@m": true}, "env": {"KEEP": "1"}}),
            );
            w(
                &p.installed_plugins,
                json!({"version": 2, "plugins": {"on@m": [{"scope": "user", "installPath": "/x"}]}}),
            );
            w(
                &p.claude_json,
                json!({"mcpServers": {"gone": {"type": "stdio", "command": "g", "env": {"T": "secret"}}}}),
            );
            f
        }

        fn paths(&self) -> ClaudePaths {
            ClaudePaths::from_home(self.home.path())
        }

        fn manifest(&self) -> Manifest {
            Manifest::parse(&format!(
                r#"
[claude]
claude_ai_connectors = "disabled"
[claude.plugins]
"on@m" = false
"new@m" = true
[claude.mcp]
gone = false
[claude.mcp.gh]
type = "http"
url = "https://example.com/mcp"
headers = {{ Authorization = "Bearer ${{GH_TOKEN}}" }}
[project.p]
path = "{}"
[project.p.env]
LOCAL = "yes"
"#,
                self.project.path().display()
            ))
            .unwrap()
        }

        fn ctx<'a>(&self, runner: &'a MockRunner, env: &[(&str, &str)]) -> Ctx<'a> {
            Ctx {
                paths: self.paths(),
                runner,
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<BTreeMap<_, _>>(),
            }
        }
    }

    #[test]
    fn apply_uses_cli_never_writes_claude_json_and_reverts() {
        let f = Fixture::new();
        let runner = MockRunner::default();
        let ctx = f.ctx(&runner, &[("GH_TOKEN", "tok123")]);
        let m = f.manifest();
        let r = m.resolve(None, Some(f.project.path()), &ctx.paths.home);
        let claude_json_before = fs::read(&ctx.paths.claude_json).unwrap();
        let settings_before = fs::read_to_string(&ctx.paths.settings).unwrap();

        let mut out = Vec::new();
        let outcome = apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut out,
        )
        .unwrap();
        let ApplyOutcome::Applied { backup_id, actions } = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(actions, 6);

        let cmds = runner.commands();
        assert_eq!(
            cmds,
            [
                "claude plugin install new@m -s user",
                "claude plugin disable on@m -s user",
                "claude mcp remove gone -s user",
                "claude mcp add-json -s user gh -",
            ]
        );
        // Expanded secret goes via stdin, never argv.
        let add = &runner.calls.borrow()[3];
        assert!(add.stdin.as_deref().unwrap().contains("Bearer tok123"));
        assert!(!add.args.iter().any(|a| a.contains("tok123")));

        assert_eq!(
            fs::read(&ctx.paths.claude_json).unwrap(),
            claude_json_before,
            "~/.claude.json must never be written"
        );
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&ctx.paths.settings).unwrap()).unwrap();
        assert_eq!(settings["env"]["ENABLE_CLAUDEAI_MCP_SERVERS"], "false");
        assert_eq!(settings["env"]["KEEP"], "1");
        assert_eq!(settings["theme"], "auto");
        let local_path = project_settings_local(f.project.path());
        let local: Value = serde_json::from_str(&fs::read_to_string(&local_path).unwrap()).unwrap();
        assert_eq!(local["env"]["LOCAL"], "yes");

        let backups = list_backups(&ctx.paths).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].status, "applied");
        assert_eq!(
            backups[0].executed[2].previous.as_ref().unwrap()["command"],
            "g"
        );
        let mode = fs::metadata(ctx.paths.backups_dir().join(&backup_id))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);

        // Revert: inverse CLI actions in reverse order, then file restore.
        let revert_runner = MockRunner::default();
        let ctx2 = f.ctx(&revert_runner, &[]);
        let id = revert(&ctx2, None, &mut Vec::new()).unwrap();
        assert_eq!(id, backup_id);
        assert_eq!(
            revert_runner.commands(),
            [
                "claude mcp remove gh -s user",
                "claude mcp add-json -s user gone -",
                "claude plugin enable on@m -s user",
                "claude plugin uninstall new@m --keep-data -s user",
            ]
        );
        let readd = &revert_runner.calls.borrow()[1];
        assert_eq!(
            serde_json::from_str::<Value>(readd.stdin.as_deref().unwrap()).unwrap()["env"]["T"],
            "secret"
        );
        assert_eq!(
            fs::read_to_string(&ctx.paths.settings).unwrap(),
            settings_before
        );
        assert!(
            !local_path.exists(),
            "file that did not exist before apply is removed"
        );
        assert_eq!(
            fs::read(&ctx.paths.claude_json).unwrap(),
            claude_json_before
        );
        assert!(
            revert(&ctx2, Some(&id), &mut Vec::new()).is_err(),
            "double revert refused"
        );
    }

    #[test]
    fn refuses_missing_env_secret_lint_and_no_yes() {
        let f = Fixture::new();
        let runner = MockRunner::default();
        let m = f.manifest();

        let ctx = f.ctx(&runner, &[]);
        let r = m.resolve(None, None, &ctx.paths.home);
        let err = apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("GH_TOKEN"), "{err}");

        let bad =
            Manifest::parse("[claude.mcp.x]\ncommand = \"x\"\nenv = { API_KEY = \"literal\" }\n")
                .unwrap();
        let r2 = bad.resolve(None, None, &ctx.paths.home);
        let err = apply(
            &ctx,
            &bad,
            &r2,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("secret lint"), "{err}");

        let ctx = f.ctx(&runner, &[("GH_TOKEN", "t")]);
        let err = apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: false,
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--yes"));
        let dry = apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: true,
                yes: false,
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert!(matches!(dry, ApplyOutcome::DryRun(_)));
        assert!(runner.calls.borrow().is_empty());
        assert!(list_backups(&ctx.paths).unwrap().is_empty());
    }

    #[test]
    fn failed_cli_step_stops_and_is_revertible() {
        let f = Fixture::new();
        let runner = MockRunner::with_replies([
            CmdOutput::ok(""),
            CmdOutput {
                code: 2,
                stdout: String::new(),
                stderr: "nope".into(),
            },
        ]);
        let ctx = f.ctx(&runner, &[("GH_TOKEN", "t")]);
        let m = f.manifest();
        let r = m.resolve(None, None, &ctx.paths.home);
        let err = apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("loadout revert --backup"));
        assert_eq!(runner.calls.borrow().len(), 2);
        let b = &list_backups(&ctx.paths).unwrap()[0];
        assert_eq!(b.status, "failed");
        assert_eq!(b.executed.len(), 1);

        let rr = MockRunner::default();
        revert(&f.ctx(&rr, &[]), None, &mut Vec::new()).unwrap();
        assert_eq!(
            rr.commands(),
            ["claude plugin uninstall new@m --keep-data -s user"]
        );
    }
}
