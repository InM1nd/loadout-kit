use std::collections::BTreeMap;
use std::ffi::OsString;

use claude_core::ClaudePaths;

use crate::runner::CommandRunner;

/// Everything a command needs from the outside world, injectable for tests.
pub struct Ctx<'a> {
    pub paths: ClaudePaths,
    pub runner: &'a dyn CommandRunner,
    /// Environment snapshot used for `${VAR}` expansion and `PATH` lookup.
    pub env: BTreeMap<String, String>,
}

impl Ctx<'_> {
    pub fn lookup(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }

    pub fn path_var(&self) -> OsString {
        self.env.get("PATH").cloned().unwrap_or_default().into()
    }
}
