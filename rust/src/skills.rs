//! Skills: `SKILL.md` files (YAML-ish frontmatter + markdown instructions)
//! discovered under `.agents/skills/<name>/` and `skills/<name>/` in the
//! project. `/name rest` activates a skill for the session: its
//! instructions become context (budgeted, not part of the transcript) and
//! `rest` is what the model is asked.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// False when the frontmatter says `disable-model-invocation: true`:
    /// such skills are left out of the catalog the model sees.
    pub model_invoked: bool,
    pub source: PathBuf,
    pub instructions: String,
}

/// Directories searched, in order; the first skill with a name wins.
const ROOTS: [&str; 2] = [".agents/skills", "skills"];

/// Parse a `SKILL.md`. Frontmatter is flat `key: value` lines (quotes
/// stripped, `#` comments skipped); `name` is required.
pub fn parse(raw: &str, source: &Path) -> Result<Skill, String> {
    let missing = || format!("missing YAML frontmatter in {}", source.display());
    let rest = raw.strip_prefix("---").ok_or_else(missing)?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .ok_or_else(missing)?;
    let (front, body) = rest
        .split_once("\n---")
        .filter(|(_, after)| {
            after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n")
        })
        .ok_or_else(missing)?;

    let mut field = std::collections::HashMap::new();
    for line in front.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let unquoted = ['"', '\'']
            .iter()
            .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
            .unwrap_or(value);
        field.insert(key.trim(), unquoted.to_string());
    }
    let name = field
        .get("name")
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("frontmatter missing \"name\" in {}", source.display()))?;
    Ok(Skill {
        name: name.clone(),
        description: field.get("description").cloned().unwrap_or_default(),
        model_invoked: field.get("disable-model-invocation").map(String::as_str) != Some("true"),
        source: source.to_path_buf(),
        instructions: body.trim().to_string(),
    })
}

#[derive(Debug, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
    /// One line per skill skipped while loading.
    pub warnings: Vec<String>,
}

impl SkillRegistry {
    /// Every skill under the project's skill roots; each one skipped
    /// (unparsable or a duplicate name) leaves a warning.
    pub fn load(cwd: &Path) -> Self {
        let mut registry = Self::default();
        for root in ROOTS {
            let Ok(entries) = std::fs::read_dir(cwd.join(root)) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for dir in dirs {
                let Ok(raw) = std::fs::read_to_string(dir.join("SKILL.md")) else {
                    continue;
                };
                match parse(&raw, &dir) {
                    Ok(skill) if registry.get(&skill.name).is_some() => {
                        registry.warnings.push(format!(
                            "duplicate skill \"{}\" in {}, keeping the first",
                            skill.name,
                            dir.display()
                        ))
                    }
                    Ok(skill) => registry.skills.push(skill),
                    Err(e) => registry.warnings.push(format!("skipping skill: {e}")),
                }
            }
        }
        registry
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    /// `/name rest` → the skill and what to ask the model (`rest`, or a
    /// request to use the skill when nothing follows). `None` when the text
    /// does not start with a known skill.
    pub fn expand(&self, text: &str) -> Option<(&Skill, String)> {
        let (head, rest) = text
            .strip_prefix('/')?
            .split_once(char::is_whitespace)
            .unwrap_or((&text[1..], ""));
        let skill = self.get(head)?;
        let rest = rest.trim();
        let ask = if rest.is_empty() {
            format!("Use the {} skill: {}", skill.name, skill.description)
        } else {
            rest.to_string()
        };
        Some((skill, ask))
    }

    /// The model-invocable skills, for the system prompt.
    pub fn catalog(&self) -> Option<String> {
        let lines: Vec<String> = self
            .skills
            .iter()
            .filter(|s| s.model_invoked)
            .map(|s| format!("- {}: {}", s.name, s.description))
            .collect();
        (!lines.is_empty()).then(|| {
            format!(
                "Available skills (behavioral guides you can reference when relevant):\n{}",
                lines.join("\n")
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, dir: &str, body: &str) {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn parses_frontmatter_and_body() {
        let skill = parse(
            "---\n# comment\nname: \"tdd\"\ndescription: 'Red, green: refactor'\ndisable-model-invocation: true\n---\n\n# TDD\nWrite the test first.\n",
            Path::new("s/tdd"),
        )
        .unwrap();
        assert_eq!(skill.name, "tdd");
        assert_eq!(skill.description, "Red, green: refactor");
        assert!(!skill.model_invoked);
        assert_eq!(skill.instructions, "# TDD\nWrite the test first.");

        let crlf = parse("---\r\nname: x\r\n---\r\nbody", Path::new("x")).unwrap();
        assert_eq!(
            (
                crlf.name.as_str(),
                crlf.instructions.as_str(),
                crlf.model_invoked
            ),
            ("x", "body", true)
        );
        assert!(
            parse("no frontmatter", Path::new("a"))
                .unwrap_err()
                .contains("missing YAML")
        );
        assert!(
            parse("---\ndescription: d\n---\n", Path::new("a"))
                .unwrap_err()
                .contains("\"name\"")
        );
        assert!(
            parse("---\nname: a\n---x\n", Path::new("a")).is_err(),
            "fence must end its line"
        );
    }

    #[test]
    fn loads_both_roots_first_name_wins_and_reports_bad_skills() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            ".agents/skills/b",
            "---\nname: grill\ndescription: first\n---\nA",
        );
        write(
            root,
            ".agents/skills/a",
            "---\nname: tdd\ndescription: t\ndisable-model-invocation: true\n---\nB",
        );
        write(
            root,
            "skills/c",
            "---\nname: grill\ndescription: second\n---\nC",
        );
        write(root, "skills/d", "oops");
        std::fs::create_dir_all(root.join("skills/empty")).unwrap();

        let registry = SkillRegistry::load(root);
        let warnings = &registry.warnings;
        let names: Vec<&str> = registry.list().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["tdd", "grill"]);
        assert_eq!(registry.get("grill").unwrap().description, "first");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(
            registry.catalog().unwrap(),
            "Available skills (behavioral guides you can reference when relevant):\n- grill: first"
        );
        assert!(SkillRegistry::default().catalog().is_none());
    }

    #[test]
    fn expands_a_slash_invocation() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "skills/g",
            "---\nname: grill\ndescription: Grill the plan\n---\nAsk hard questions.",
        );
        let registry = SkillRegistry::load(dir.path());
        let (skill, ask) = registry.expand("/grill  my migration plan ").unwrap();
        assert_eq!(
            (skill.name.as_str(), ask.as_str()),
            ("grill", "my migration plan")
        );
        assert_eq!(
            registry.expand("/grill").unwrap().1,
            "Use the grill skill: Grill the plan"
        );
        assert!(registry.expand("/grillx").is_none());
        assert!(registry.expand("grill me").is_none());
        assert!(registry.expand("/").is_none());
    }
}
