//! Injectable process execution so `probe`/`apply`/`revert` are testable
//! without a real `claude` binary.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Piped to stdin (used to keep secrets off the command line).
    pub stdin: Option<String>,
}

impl Cmd {
    pub fn claude<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: "claude".into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: None,
            stdin: None,
        }
    }

    pub fn cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.cwd = cwd;
        self
    }

    pub fn stdin(mut self, s: String) -> Self {
        self.stdin = Some(s);
        self
    }

    pub fn display(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn success(&self) -> bool {
        self.code == 0
    }
}

pub trait CommandRunner {
    fn run(&self, cmd: &Cmd) -> Result<CmdOutput>;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, cmd: &Cmd) -> Result<CmdOutput> {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args)
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(d) = &cmd.cwd {
            c.current_dir(d);
        }
        let mut child = c
            .spawn()
            .with_context(|| format!("spawning `{}`", cmd.program))?;
        if let Some(input) = &cmd.stdin {
            child
                .stdin
                .take()
                .context("stdin not piped")?
                .write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        Ok(CmdOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Records every command; replies from a queue (default: success, empty output).
#[derive(Default)]
pub struct MockRunner {
    pub calls: RefCell<Vec<Cmd>>,
    pub replies: RefCell<VecDeque<CmdOutput>>,
}

impl MockRunner {
    pub fn with_replies(replies: impl IntoIterator<Item = CmdOutput>) -> Self {
        Self {
            calls: RefCell::default(),
            replies: RefCell::new(replies.into_iter().collect()),
        }
    }

    pub fn commands(&self) -> Vec<String> {
        self.calls.borrow().iter().map(Cmd::display).collect()
    }
}

impl CommandRunner for MockRunner {
    fn run(&self, cmd: &Cmd) -> Result<CmdOutput> {
        self.calls.borrow_mut().push(cmd.clone());
        if cmd.args == ["--version"] {
            return Ok(CmdOutput::ok("2.1.327 (Claude Code)"));
        }
        Ok(self.replies.borrow_mut().pop_front().unwrap_or_default())
    }
}
