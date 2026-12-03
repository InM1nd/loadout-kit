//! Plugin component discovery: default `skills/`, `agents/`, `commands/`
//! directories plus custom paths declared in `.claude-plugin/plugin.json`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::fsutil::read_json;
use crate::skill::{self, SkillInfo};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginComponents {
    pub skills: Vec<SkillInfo>,
    pub agents: usize,
    pub commands: usize,
    /// Frontmatter tokens of skills + agents + commands.
    pub always_on_tokens: u64,
}

/// `plugin.json` field as a list of paths relative to the plugin root.
fn custom_paths(manifest: Option<&Value>, key: &str, root: &Path) -> Vec<PathBuf> {
    let paths = match manifest.and_then(|m| m.get(key)) {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    paths.into_iter().map(|p| root.join(p)).collect()
}

/// Markdown files: a `.md` path itself, or the `.md` files in a directory.
fn markdown_files(p: &Path) -> Vec<PathBuf> {
    if p.is_file() {
        return vec![p.to_path_buf()];
    }
    fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "md"))
                .collect()
        })
        .unwrap_or_default()
}

fn md_tokens(files: &BTreeSet<PathBuf>) -> u64 {
    files
        .iter()
        .filter_map(|f| fs::read_to_string(f).ok())
        .filter_map(|t| skill::parse_frontmatter(&t))
        .map(|f| f.always_on_tokens())
        .sum()
}

pub fn components(root: &Path) -> PluginComponents {
    let manifest = read_json(&root.join(".claude-plugin").join("plugin.json"))
        .ok()
        .flatten();
    let m = manifest.as_ref();

    // Custom paths supplement the default directories; dedupe by SKILL.md path.
    let mut seen = BTreeSet::new();
    let mut skills = Vec::new();
    let skill_roots = std::iter::once(root.join("skills")).chain(custom_paths(m, "skills", root));
    for dir in skill_roots {
        let found = if dir.join("SKILL.md").is_file() {
            let parent = dir.parent().unwrap_or(&dir).to_path_buf();
            let name = dir.file_name().map(|n| n.to_owned()).unwrap_or_default();
            skill::scan_skills_dir(&parent)
                .into_iter()
                .filter(|s| s.dir_name.as_str() == name)
                .collect()
        } else {
            skill::scan_skills_dir(&dir)
        };
        skills.extend(found.into_iter().filter(|s| seen.insert(s.path.clone())));
    }

    let collect = |key: &str| -> BTreeSet<PathBuf> {
        std::iter::once(root.join(key))
            .chain(custom_paths(m, key, root))
            .flat_map(|p| markdown_files(&p))
            .collect()
    };
    let agents = collect("agents");
    let commands = collect("commands");
    let skill_tokens: u64 = skills.iter().map(SkillInfo::always_on_tokens).sum();
    PluginComponents {
        always_on_tokens: skill_tokens + md_tokens(&agents) + md_tokens(&commands),
        agents: agents.len(),
        commands: commands.len(),
        skills,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn default_and_custom_paths() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(
            &r.join("skills/a/SKILL.md"),
            "---\nname: a\ndescription: aaaa\n---\n",
        );
        write(
            &r.join("skills/nested/b/SKILL.md"),
            "---\nname: b\ndescription: bbbb\n---\n",
        );
        write(
            &r.join("skills/nested/c/SKILL.md"),
            "---\nname: c\ndescription: cccc\n---\n",
        );
        write(
            &r.join("extra/d/SKILL.md"),
            "---\nname: d\ndescription: dddd\n---\n",
        );
        write(
            &r.join("agents/x.md"),
            "---\nname: x\ndescription: agent\n---\n",
        );
        write(&r.join("cmds/y.md"), "---\ndescription: cmd\n---\n");
        write(
            &r.join(".claude-plugin/plugin.json"),
            r#"{"skills": ["./skills/nested/b", "./extra", "./skills/a"], "commands": "./cmds/y.md"}"#,
        );
        let c = components(r);
        let names: Vec<&str> = c.skills.iter().map(|s| s.dir_name.as_str()).collect();
        assert_eq!(names, ["a", "b", "d"]);
        assert_eq!(c.agents, 1);
        assert_eq!(c.commands, 1);
        // skills 3×(1+1), agent 1+2, command 1
        assert_eq!(c.always_on_tokens, 6 + 3 + 1);
    }

    #[test]
    fn missing_plugin_dir_is_empty() {
        assert_eq!(
            components(Path::new("/nonexistent")),
            PluginComponents::default()
        );
    }
}
