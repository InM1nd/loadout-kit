//! Shared primitives for Claude Code tooling: path discovery, live config
//! reading, transcript usage parsing, LiteLLM rates and small utilities.

pub mod fsutil;
pub mod live;
pub mod paths;
pub mod plugin;
pub mod rates;
pub mod skill;
pub mod time;
pub mod tokens;
pub mod usage;

pub use paths::ClaudePaths;
