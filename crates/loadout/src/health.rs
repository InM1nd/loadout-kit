//! Offline MCP healthcheck: binary resolution against the non-interactive
//! `PATH`, executable bit, and `#!` interpreter resolution.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::manifest::{McpSpec, McpType};
use crate::secrets::{self, EnvLookup};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    MissingBinary,
    BrokenShebang,
    NotExecutable,
    Http,
}

impl HealthStatus {
    pub fn is_broken(self) -> bool {
        matches!(
            self,
            Self::MissingBinary | Self::BrokenShebang | Self::NotExecutable
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpHealth {
    pub name: String,
    pub status: HealthStatus,
    pub detail: String,
}

pub fn which(cmd: &str, path_var: &OsStr) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return p.exists().then_some(p);
    }
    std::env::split_paths(path_var)
        .map(|d| d.join(cmd))
        .find(|p| p.is_file())
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `Some(interpreter argv)` if the file starts with `#!`.
fn read_shebang(p: &Path) -> Option<Vec<String>> {
    let mut buf = [0u8; 256];
    let n = fs::File::open(p).ok()?.read(&mut buf).ok()?;
    let rest = buf[..n].strip_prefix(b"#!")?;
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    let line = String::from_utf8_lossy(&rest[..end]);
    Some(line.split_whitespace().map(str::to_owned).collect())
}

/// Check that a script's interpreter resolves. Handles `#!/usr/bin/env [-S] x`.
fn check_shebang(p: &Path, path_var: &OsStr) -> Result<(), String> {
    let Some(argv) = read_shebang(p) else {
        return Ok(());
    };
    let Some(interp) = argv.first() else {
        return Err("empty shebang".into());
    };
    if !is_executable(Path::new(interp)) {
        return Err("shebang interpreter not found or not executable".into());
    }
    if Path::new(interp).file_name() == Some(OsStr::new("env")) {
        let Some(target) = argv[1..]
            .iter()
            .find(|a| !a.starts_with('-') && !a.contains('='))
        else {
            return Err("`#!/usr/bin/env` without an interpreter".into());
        };
        match which(target, path_var) {
            Some(t) if is_executable(&t) => {}
            _ => {
                return Err("shebang interpreter is not on the non-interactive PATH".into());
            }
        }
    }
    Ok(())
}

const SCRIPT_EXTS: &[&str] = &["js", "mjs", "cjs", "ts", "py"];

pub fn check(name: &str, spec: &McpSpec, path_var: &OsStr, lookup: &EnvLookup) -> McpHealth {
    let h = |status, detail: String| McpHealth {
        name: name.to_owned(),
        status,
        detail,
    };
    if spec.kind != McpType::Stdio {
        let endpoint = spec
            .url
            .as_deref()
            .and_then(|value| url::Url::parse(value).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .map_or_else(
                || "configured endpoint".into(),
                |url| url.origin().ascii_serialization(),
            );
        return h(
            HealthStatus::Http,
            format!(
                "{} {} (not contacted; offline check)",
                spec.kind.as_str(),
                endpoint
            ),
        );
    }
    let Some(raw) = spec.command.as_deref() else {
        return h(HealthStatus::MissingBinary, "no command configured".into());
    };
    let Ok(cmd) = secrets::expand(raw, lookup) else {
        return h(
            HealthStatus::MissingBinary,
            "command references an unset environment variable".into(),
        );
    };
    let Some(path) = which(&cmd, path_var) else {
        return h(
            HealthStatus::MissingBinary,
            "command not found on PATH".into(),
        );
    };
    if !is_executable(&path) {
        return h(
            HealthStatus::NotExecutable,
            "command is not executable".into(),
        );
    }
    if let Err(e) = check_shebang(&path, path_var) {
        return h(HealthStatus::BrokenShebang, e);
    }
    // `node /abs/script.js`: the script must exist too.
    if let Some(script) = spec.args.first()
        && script.starts_with('/')
        && Path::new(script)
            .extension()
            .is_some_and(|e| SCRIPT_EXTS.iter().any(|x| e == *x))
        && !Path::new(script).exists()
    {
        return h(HealthStatus::MissingBinary, "script not found".into());
    }
    h(HealthStatus::Ok, "command is executable".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn script(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn stdio(cmd: &str) -> McpSpec {
        McpSpec {
            command: Some(cmd.into()),
            ..Default::default()
        }
    }

    fn none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn statuses() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let path_var = OsString::from(&bin);
        script(&bin, "myinterp", "#!/bin/sh\n", 0o755);
        let ok = script(d.path(), "ok.sh", "#!/bin/sh\necho hi\n", 0o755);
        let env_ok = script(d.path(), "env-ok", "#!/usr/bin/env myinterp\n", 0o755);
        let env_bad = script(
            d.path(),
            "env-bad",
            "#!/usr/bin/env node\nconsole.log(1)\n",
            0o755,
        );
        let env_s_bad = script(
            d.path(),
            "env-s-bad",
            "#!/usr/bin/env -S node --flag\n",
            0o755,
        );
        let abs_bad = script(d.path(), "abs-bad", "#!/nonexistent/python3\n", 0o755);
        let noexec = script(d.path(), "noexec", "#!/bin/sh\n", 0o644);

        let st = |spec: &McpSpec| check("s", spec, &path_var, &none).status;
        assert_eq!(st(&stdio(ok.to_str().unwrap())), HealthStatus::Ok);
        assert_eq!(st(&stdio(env_ok.to_str().unwrap())), HealthStatus::Ok);
        assert_eq!(st(&stdio("myinterp")), HealthStatus::Ok);
        assert_eq!(
            st(&stdio(env_bad.to_str().unwrap())),
            HealthStatus::BrokenShebang
        );
        assert_eq!(
            st(&stdio(env_s_bad.to_str().unwrap())),
            HealthStatus::BrokenShebang
        );
        assert_eq!(
            st(&stdio(abs_bad.to_str().unwrap())),
            HealthStatus::BrokenShebang
        );
        assert_eq!(
            st(&stdio(noexec.to_str().unwrap())),
            HealthStatus::NotExecutable
        );
        assert_eq!(
            st(&stdio("definitely-not-a-binary-xyz")),
            HealthStatus::MissingBinary
        );
        assert_eq!(st(&stdio("/no/such/file")), HealthStatus::MissingBinary);

        let mut with_script = stdio(ok.to_str().unwrap());
        with_script.args = vec!["/no/such/index.js".into()];
        assert_eq!(st(&with_script), HealthStatus::MissingBinary);

        let http = McpSpec {
            kind: McpType::Http,
            url: Some("https://x".into()),
            ..Default::default()
        };
        assert_eq!(st(&http), HealthStatus::Http);
        assert!(!HealthStatus::Http.is_broken());
        assert!(HealthStatus::BrokenShebang.is_broken());
    }

    #[test]
    fn http_health_reports_only_redacted_origin() {
        let spec = McpSpec {
            kind: McpType::Http,
            url: Some("https://user:pass@example.com:8443/mcp?access_token=secret#fragment".into()),
            ..Default::default()
        };
        let health = check("s", &spec, OsStr::new(""), &none);
        assert_eq!(
            health.detail,
            "http https://example.com:8443 (not contacted; offline check)"
        );
    }

    #[test]
    fn expands_command_vars() {
        let d = tempfile::tempdir().unwrap();
        script(d.path(), "ok", "#!/bin/sh\n", 0o755);
        let dir = d.path().to_string_lossy().into_owned();
        let lookup = move |k: &str| (k == "DIR").then(|| dir.clone());
        let h = check("s", &stdio("${DIR}/ok"), OsStr::new(""), &lookup);
        assert_eq!(h.status, HealthStatus::Ok, "{}", h.detail);
        assert_eq!(h.detail, "command is executable");
    }
}
