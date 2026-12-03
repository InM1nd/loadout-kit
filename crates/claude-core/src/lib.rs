//! Shared primitives for Claude Code tooling: path discovery, live config
//! reading, transcript/session parsing, LiteLLM rates + pricing and small
//! utilities.

pub mod fsutil;
pub mod live;
pub mod paths;
pub mod plugin;
pub mod pricing;
pub mod rates;
pub mod skill;
pub mod time;
pub mod tokens;
pub mod transcript;
pub mod usage;

pub use paths::ClaudePaths;
