//! Skill / agent / command markdown frontmatter. Only the frontmatter
//! (name + description) is always loaded into context; bodies load on demand.

use std::fs;
use std::path::{Path, PathBuf};

use crate::tokens;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    /// `disable-model-invocation: true` hides the entry from the model's
    /// context (slash-command only), so it costs no always-on tokens.
    pub disable_model_invocation: bool,
    /// Raw frontmatter text between the `---` fences.
    pub raw: String,
}

impl Frontmatter {
    /// Tokens this entry adds to every session (name + description).
    pub fn always_on_tokens(&self) -> u64 {
        if self.disable_model_invocation {
            return 0;
        }
        let name = self.name.as_deref().unwrap_or_default();
        let desc = self.description.as_deref().unwrap_or_default();
        tokens::estimate(name) + tokens::estimate(desc)
    }
}

/// Parse a leading `---`-fenced frontmatter block. Handles single-line
/// `key: value` pairs, optional quotes, and `>`/`|` folded blocks.
pub fn parse_frontmatter(text: &str) -> Option<Frontmatter> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut raw = Vec::new();
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            break;
        }
        raw.push(line);
    }
    let field = |key: &str| -> Option<String> {
        let prefix = format!("{key}:");
        let idx = raw.iter().position(|l| l.starts_with(&prefix))?;
        let value = raw[idx][prefix.len()..].trim();
        if value.is_empty() || value == ">" || value == "|" || value == ">-" || value == "|-" {
            let block: Vec<&str> = raw[idx + 1..]
                .iter()
                .take_while(|l| l.starts_with(' ') || l.starts_with('\t') || l.is_empty())
                .map(|l| l.trim())
                .collect();
            return Some(block.join(" ").trim().to_string());
        }
        Some(value.trim_matches(|c| c == '"' || c == '\'').to_string())
    };
    Some(Frontmatter {
        name: field("name"),
        description: field("description"),
        disable_model_invocation: field("disable-model-invocation").as_deref() == Some("true"),
        raw: raw.join("\n"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub dir_name: String,
    pub path: PathBuf,
    pub frontmatter: Option<Frontmatter>,
    /// sha256 of SKILL.md, used as the component version for probe caching.
    pub sha256: String,
}

impl SkillInfo {
    pub fn always_on_tokens(&self) -> u64 {
        match &self.frontmatter {
            Some(f) => f.always_on_tokens(),
            None => tokens::estimate(&self.dir_name),
        }
    }
}

/// Skills are `<dir>/<name>/SKILL.md`. Directories without SKILL.md are skipped.
pub fn scan_skills_dir(dir: &Path) -> Vec<SkillInfo> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SkillInfo> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path().join("SKILL.md");
            let text = fs::read_to_string(&path).ok()?;
            Some(SkillInfo {
                dir_name: e.file_name().to_string_lossy().into_owned(),
                frontmatter: parse_frontmatter(&text),
                sha256: crate::fsutil::sha256_hex(text.as_bytes()),
                path,
            })
        })
        .collect();
    out.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_and_quoted() {
        let f = parse_frontmatter(
            "---\nname: adapt\ndescription: \"Adapt designs.\"\nversion: 2\n---\nbody",
        )
        .unwrap();
        assert_eq!(f.name.as_deref(), Some("adapt"));
        assert_eq!(f.description.as_deref(), Some("Adapt designs."));
        assert_eq!(f.always_on_tokens(), 2 + 4);
    }

    #[test]
    fn disabled_model_invocation_costs_nothing() {
        let f = parse_frontmatter(
            "---\nname: x\ndescription: long text here\ndisable-model-invocation: true\n---\n",
        )
        .unwrap();
        assert!(f.disable_model_invocation);
        assert_eq!(f.always_on_tokens(), 0);
    }

    #[test]
    fn parses_folded_block() {
        let f = parse_frontmatter(
            "---\nname: x\ndescription: >\n  line one\n  line two\nother: y\n---\n",
        )
        .unwrap();
        assert_eq!(f.description.as_deref(), Some("line one line two"));
    }

    #[test]
    fn no_frontmatter() {
        assert!(parse_frontmatter("# title").is_none());
    }

    #[test]
    fn scans_only_dirs_with_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        std::fs::write(
            dir.path().join("a/SKILL.md"),
            "---\nname: a\ndescription: d\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("synced/x")).unwrap();
        let skills = scan_skills_dir(dir.path());
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].dir_name, "a");
        assert_eq!(skills[0].sha256.len(), 64);
    }
}
