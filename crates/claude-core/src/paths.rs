use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Every filesystem location loadout-kit reads or writes. Injectable so tests
/// run against a `TempDir` and never touch the real `$HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudePaths {
    pub home: PathBuf,
    pub claude_dir: PathBuf,
    pub claude_json: PathBuf,
    pub settings: PathBuf,
    pub installed_plugins: PathBuf,
    pub skills_dir: PathBuf,
    pub projects_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl ClaudePaths {
    /// Default layout rooted at `home`.
    pub fn from_home(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let claude_dir = home.join(".claude");
        Self {
            claude_json: home.join(".claude.json"),
            settings: claude_dir.join("settings.json"),
            installed_plugins: claude_dir.join("plugins").join("installed_plugins.json"),
            skills_dir: claude_dir.join("skills"),
            projects_dir: claude_dir.join("projects"),
            cache_dir: home.join(".cache").join("loadout-kit"),
            data_dir: home.join(".local").join("share").join("loadout-kit"),
            claude_dir,
            home,
        }
    }

    /// Layout rooted at `$HOME`.
    pub fn discover() -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(Self::from_home(home))
    }

    pub fn global_claude_md(&self) -> PathBuf {
        self.claude_dir.join("CLAUDE.md")
    }

    pub fn probes_cache(&self) -> PathBuf {
        self.cache_dir.join("probes.json")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }
}

/// `<project>/.claude/settings.json`
pub fn project_settings(project: &Path) -> PathBuf {
    project.join(".claude").join("settings.json")
}

/// `<project>/.claude/settings.local.json`
pub fn project_settings_local(project: &Path) -> PathBuf {
    project.join(".claude").join("settings.local.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_rooted_at_home() {
        let p = ClaudePaths::from_home("/h");
        assert_eq!(p.claude_json, PathBuf::from("/h/.claude.json"));
        assert_eq!(p.settings, PathBuf::from("/h/.claude/settings.json"));
        assert_eq!(
            p.installed_plugins,
            PathBuf::from("/h/.claude/plugins/installed_plugins.json")
        );
        assert_eq!(p.skills_dir, PathBuf::from("/h/.claude/skills"));
        assert_eq!(p.projects_dir, PathBuf::from("/h/.claude/projects"));
        assert_eq!(p.cache_dir, PathBuf::from("/h/.cache/loadout-kit"));
        assert_eq!(p.data_dir, PathBuf::from("/h/.local/share/loadout-kit"));
        assert_eq!(
            project_settings_local(Path::new("/r")),
            PathBuf::from("/r/.claude/settings.local.json")
        );
    }
}
