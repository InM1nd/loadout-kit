//! `loadout apply` / `loadout revert`.
//!
//! Plugin and MCP changes go exclusively through the official `claude` CLI;
//! `~/.claude.json` is never written. Only `settings.json` (`env`) and
//! `<project>/.claude/settings.local.json` are written, atomically, after a
//! timestamped backup.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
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
use crate::secrets;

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
    #[serde(default)]
    pub reversed_actions: usize,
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

pub fn require_clean_manifest(m: &Manifest) -> Result<()> {
    let errs = secrets::lint(m);
    if !errs.is_empty() {
        let lines: Vec<String> = errs
            .iter()
            .map(|e| format!("{}.{}: {}", e.path, e.key, e.message))
            .collect();
        bail!(
            "secret lint errors in loadout.toml:\n  {}",
            lines.join("\n  ")
        );
    }
    Ok(())
}

/// Refuse when the manifest has secret literals or references unset vars.
pub fn preflight(ctx: &Ctx, m: &Manifest, r: &Resolved) -> Result<()> {
    require_clean_manifest(m)?;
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
    let mut next = 2;
    loop {
        let dir = root.join(&id);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                id = format!("{base}-{next}");
                next += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

fn snapshot(dir: &Path, files: &[PathBuf]) -> Result<Vec<FileBackup>> {
    files
        .iter()
        .enumerate()
        .map(|(i, original)| {
            let stored = match fs::read(original) {
                Ok(contents) => {
                    let name = format!(
                        "file-{i}-{}",
                        original.file_name().unwrap_or_default().to_string_lossy()
                    );
                    fsutil::write_atomic(&dir.join(&name), &contents)
                        .with_context(|| format!("backing up {}", original.display()))?;
                    Some(name)
                }
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("reading {}", original.display())),
            };
            Ok(FileBackup {
                original: original.clone(),
                stored,
            })
        })
        .collect()
}

fn scoped(command: &[&str], scope: &str, project: &Option<PathBuf>, args: &[&str]) -> Cmd {
    Cmd::claude(
        command
            .iter()
            .copied()
            .chain(["-s", scope, "--"])
            .chain(args.iter().copied()),
    )
    .cwd(project.clone())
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
        bail!("`{}` failed (exit {})", cmd.display(), out.code);
    }
    Ok(())
}

fn require_mcp_stdin(ctx: &Ctx) -> Result<()> {
    let response = ctx.runner.run(&Cmd::claude(["--version"]))?;
    let version = response
        .stdout
        .split_whitespace()
        .next()
        .unwrap_or_default();
    let mut parts = version.split('.').map(str::parse::<u32>);
    if let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
        && response.success()
        && (major, minor, patch) >= (2, 1, 327)
    {
        return Ok(());
    }
    bail!("MCP changes require Claude Code 2.1.327 or later for secure JSON input via stdin")
}

fn execute(ctx: &Ctx, action: &Action, live: &LiveConfig) -> Result<Option<Value>> {
    match action {
        Action::PluginInstall {
            plugin,
            scope,
            project,
        } => run_cli(
            ctx,
            &scoped(&["plugin", "install"], scope, project, &[plugin]),
        )?,
        Action::PluginEnable {
            plugin,
            scope,
            project,
        } => run_cli(
            ctx,
            &scoped(&["plugin", "enable"], scope, project, &[plugin]),
        )?,
        Action::PluginDisable {
            plugin,
            scope,
            project,
        } => run_cli(
            ctx,
            &scoped(&["plugin", "disable"], scope, project, &[plugin]),
        )?,
        Action::McpAddJson {
            name,
            scope,
            project,
            spec,
        } => {
            // Claude Code expands references at runtime under its own credential policy.
            let cmd = scoped(&["mcp", "add-json"], scope, project, &[name, "-"])
                .stdin(serde_json::to_string(spec)?);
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
            run_cli(ctx, &scoped(&["mcp", "remove"], scope, project, &[name]))?;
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

    // `claude plugin enable/disable` also edits settings.json, so it is always snapshotted.
    let mut files = vec![ctx.paths.settings.clone()];
    if let Some(p) = &project {
        files.push(project_settings_local(p));
    }
    for path in &files {
        fsutil::reject_symlink(path)?;
    }
    if plan
        .actions
        .iter()
        .any(|action| matches!(action, Action::McpAddJson { .. } | Action::McpRemove { .. }))
    {
        require_mcp_stdin(ctx)?;
    }
    let (id, dir) = new_backup_dir(&ctx.paths)?;
    let mut record = BackupRecord {
        id: id.clone(),
        created_at: time::now_rfc3339(),
        status: "in_progress".into(),
        host: r.host.clone(),
        project: project.as_ref().map(|p| p.display().to_string()),
        files: snapshot(&dir, &files)?,
        executed: Vec::new(),
        reversed_actions: 0,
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
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let path = entry.path().join(RECORD);
            if !fs::symlink_metadata(&path).ok()?.is_file() {
                return None;
            }
            let record: BackupRecord =
                serde_json::from_value(fsutil::read_json(&path).ok()??).ok()?;
            (entry.file_name() == record.id.as_str()
                && record.reversed_actions <= record.executed.len())
            .then_some(record)
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn validate_restore_files(paths: &ClaudePaths, record: &BackupRecord, dir: &Path) -> Result<()> {
    let project_settings = record
        .project
        .as_deref()
        .map(Path::new)
        .map(project_settings_local);
    for file in &record.files {
        if file.original != paths.settings && Some(&file.original) != project_settings.as_ref() {
            bail!("backup {} contains an unexpected settings path", record.id);
        }
        fsutil::reject_symlink(&file.original)?;
        if let Some(name) = &file.stored {
            let mut components = Path::new(name).components();
            if !matches!(components.next(), Some(std::path::Component::Normal(_)))
                || components.next().is_some()
                || !fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file())
            {
                bail!(
                    "backup {} contains a missing or invalid settings copy",
                    record.id
                );
            }
        }
    }
    Ok(())
}

fn inverse(ex: &Executed) -> Option<Cmd> {
    Some(match &ex.action {
        Action::PluginInstall {
            plugin,
            scope,
            project,
        } => scoped(
            &["plugin", "uninstall", "--keep-data"],
            scope,
            project,
            &[plugin],
        ),
        Action::PluginEnable {
            plugin,
            scope,
            project,
        } => scoped(&["plugin", "disable"], scope, project, &[plugin]),
        Action::PluginDisable {
            plugin,
            scope,
            project,
        } => scoped(&["plugin", "enable"], scope, project, &[plugin]),
        Action::McpAddJson {
            name,
            scope,
            project,
            ..
        } => scoped(&["mcp", "remove"], scope, project, &[name]),
        Action::McpRemove {
            name,
            scope,
            project,
        } => {
            let prev = ex.previous.as_ref()?;
            scoped(&["mcp", "add-json"], scope, project, &[name, "-"]).stdin(prev.to_string())
        }
        Action::SettingsEnvUpdate { .. } | Action::ProjectLocalSettingsWrite { .. } => return None,
    })
}

/// Undo a backup in reverse order, saving progress for retries.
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
    validate_restore_files(&ctx.paths, &record, &dir)?;
    if record
        .executed
        .iter()
        .rev()
        .skip(record.reversed_actions)
        .any(|entry| matches!(entry.action, Action::McpRemove { .. }) && entry.previous.is_some())
    {
        require_mcp_stdin(ctx)?;
    }
    for ex in record.executed.iter().rev().skip(record.reversed_actions) {
        if let Some(cmd) = inverse(ex) {
            writeln!(out, "← {}", cmd.display())?;
            run_cli(ctx, &cmd).with_context(|| {
                format!(
                    "revert stopped; retry with `loadout revert --backup {}`",
                    record.id
                )
            })?;
        }
        record.reversed_actions += 1;
        record.save(&dir)?;
    }
    for f in &record.files {
        match &f.stored {
            Some(name) => fsutil::write_atomic(&f.original, &fs::read(dir.join(name))?)?,
            None => {
                fsutil::reject_symlink(&f.original)?;
                fs::remove_file(&f.original)
                    .or_else(|e| {
                        if e.kind() == ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .with_context(|| format!("removing {}", f.original.display()))?;
            }
        }
        writeln!(out, "restored {}", f.original.display())?;
    }
    record.status = "reverted".into();
    record.reverted_at = Some(time::now_rfc3339());
    record.save(&dir)?;
    writeln!(out, "reverted {}. {}", record.id, plan::SESSION_NOTE)?;
    Ok(record.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CmdOutput, MockRunner};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};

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
        fs::set_permissions(&ctx.paths.settings, fs::Permissions::from_mode(0o644)).unwrap();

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
                "claude --version",
                "claude plugin install -s user -- new@m",
                "claude plugin disable -s user -- on@m",
                "claude mcp remove -s user -- gone",
                "claude mcp add-json -s user -- gh -",
            ]
        );
        let add = &runner.calls.borrow()[4];
        assert!(add.stdin.as_deref().unwrap().contains("Bearer ${GH_TOKEN}"));
        assert!(!add.stdin.as_deref().unwrap().contains("tok123"));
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
        let backup_dir = ctx.paths.backups_dir().join(&backup_id);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&backup_dir), 0o700);
        for path in [
            &ctx.paths.settings,
            &local_path,
            &backup_dir.join(RECORD),
            &backup_dir.join(backups[0].files[0].stored.as_ref().unwrap()),
        ] {
            assert_eq!(mode(path), 0o600, "{}", path.display());
        }

        // Revert: inverse CLI actions in reverse order, then file restore.
        let revert_runner = MockRunner::default();
        let ctx2 = f.ctx(&revert_runner, &[]);
        let id = revert(&ctx2, None, &mut Vec::new()).unwrap();
        assert_eq!(id, backup_id);
        assert_eq!(
            revert_runner.commands(),
            [
                "claude --version",
                "claude mcp remove -s user -- gh",
                "claude mcp add-json -s user -- gone -",
                "claude plugin enable -s user -- on@m",
                "claude plugin uninstall --keep-data -s user -- new@m",
            ]
        );
        let readd = &revert_runner.calls.borrow()[2];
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
    fn apply_refuses_linked_settings_before_backups_or_cli_calls() {
        for existing_target in [true, false] {
            let f = Fixture::new();
            let runner = MockRunner::default();
            let ctx = f.ctx(&runner, &[("GH_TOKEN", "fixture")]);
            let m = f.manifest();
            let r = m.resolve(None, Some(f.project.path()), &ctx.paths.home);
            let (settings, target) = if existing_target {
                let target = f.home.path().join("managed-settings.json");
                fs::rename(&ctx.paths.settings, &target).unwrap();
                (ctx.paths.settings.clone(), target)
            } else {
                let settings = project_settings_local(f.project.path());
                fs::create_dir_all(settings.parent().unwrap()).unwrap();
                (settings, f.project.path().join("missing-settings.json"))
            };
            let before = fs::read(&target).ok();
            symlink(&target, &settings).unwrap();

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
            assert!(err.to_string().contains("symbolic link"));
            assert_eq!(fs::read_link(settings).unwrap(), target);
            assert_eq!(fs::read(target).ok(), before);
            assert!(!ctx.paths.backups_dir().exists());
            assert!(runner.commands().is_empty());
        }
    }

    #[test]
    fn revert_refuses_a_settings_link_before_reversing_actions() {
        let f = Fixture::new();
        let runner = MockRunner::default();
        let ctx = f.ctx(&runner, &[("GH_TOKEN", "fixture")]);
        let m = f.manifest();
        let r = m.resolve(None, Some(f.project.path()), &ctx.paths.home);
        apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap();
        let local = project_settings_local(f.project.path());
        let target = f.project.path().join("managed-settings.json");
        fs::rename(&local, &target).unwrap();
        symlink(&target, &local).unwrap();

        let before = runner.commands();
        let err = revert(&ctx, None, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("symbolic link"));
        assert_eq!(runner.commands(), before);
        assert_eq!(fs::read_link(local).unwrap(), target);
        assert_eq!(list_backups(&ctx.paths).unwrap()[0].status, "applied");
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
        assert!(!format!("{err:#}").contains("nope"));
        assert_eq!(runner.calls.borrow().len(), 3);
        let b = &list_backups(&ctx.paths).unwrap()[0];
        assert_eq!(b.status, "failed");
        assert_eq!(b.executed.len(), 1);

        let rr = MockRunner::default();
        revert(&f.ctx(&rr, &[]), None, &mut Vec::new()).unwrap();
        assert_eq!(
            rr.commands(),
            ["claude plugin uninstall --keep-data -s user -- new@m"]
        );
    }

    #[test]
    fn revert_retry_resumes_after_completed_commands() {
        let f = Fixture::new();
        let runner = MockRunner::default();
        let ctx = f.ctx(&runner, &[("GH_TOKEN", "fixture")]);
        let m = f.manifest();
        let r = m.resolve(None, None, &ctx.paths.home);
        apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap();

        let failing = MockRunner::with_replies([
            CmdOutput::ok(""),
            CmdOutput {
                code: 1,
                ..Default::default()
            },
        ]);
        let err = revert(&f.ctx(&failing, &[]), None, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("retry with"));
        assert_eq!(list_backups(&ctx.paths).unwrap()[0].status, "applied");

        let retry = MockRunner::default();
        revert(&f.ctx(&retry, &[]), None, &mut Vec::new()).unwrap();
        assert_eq!(
            retry.commands(),
            [
                "claude --version",
                "claude mcp add-json -s user -- gone -",
                "claude plugin enable -s user -- on@m",
                "claude plugin uninstall --keep-data -s user -- new@m",
            ]
        );
        assert_eq!(list_backups(&ctx.paths).unwrap()[0].status, "reverted");
    }

    #[test]
    fn revert_checks_that_settings_copies_exist_before_running_claude() {
        let f = Fixture::new();
        let runner = MockRunner::default();
        let ctx = f.ctx(&runner, &[("GH_TOKEN", "fixture")]);
        let m = f.manifest();
        let r = m.resolve(None, None, &ctx.paths.home);
        apply(
            &ctx,
            &m,
            &r,
            &ApplyOptions {
                dry_run: false,
                yes: true,
            },
            &mut Vec::new(),
        )
        .unwrap();
        let record = &list_backups(&ctx.paths).unwrap()[0];
        let copy = record.files[0].stored.as_ref().unwrap();
        fs::remove_file(ctx.paths.backups_dir().join(&record.id).join(copy)).unwrap();

        let before = runner.commands();
        let err = revert(&ctx, None, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("missing or invalid settings copy"));
        assert_eq!(runner.commands(), before);
    }
}
