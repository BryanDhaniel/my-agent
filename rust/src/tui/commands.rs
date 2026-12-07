//! Built-in slash commands and the suggestion list shown while typing one.

pub struct SlashCommand {
    /// Name without the leading slash.
    pub name: &'static str,
    pub description: &'static str,
}

/// In display order.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "help",
        description: "show commands and tips",
    },
    SlashCommand {
        name: "new",
        description: "start a fresh conversation",
    },
    SlashCommand {
        name: "session",
        description: "list, switch to, or delete sessions",
    },
    SlashCommand {
        name: "provider",
        description: "select a provider",
    },
    SlashCommand {
        name: "model",
        description: "select a model for the active provider",
    },
    SlashCommand {
        name: "effort",
        description: "set reasoning effort (low, medium, high, xhigh, max)",
    },
    SlashCommand {
        name: "stats",
        description: "show usage and activity for this session",
    },
    SlashCommand {
        name: "skills",
        description: "list available skills",
    },
    SlashCommand {
        name: "verbose",
        description: "toggle full tool output",
    },
    SlashCommand {
        name: "exit",
        description: "quit my-agent",
    },
];

/// True while the input is still a bare command token like `/se`.
pub fn is_command_token(value: &str) -> bool {
    value
        .strip_prefix('/')
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

impl SlashCommand {
    /// Skills as commands, after the built-ins in suggestions.
    pub fn from_skills(skills: &[crate::skills::Skill]) -> Vec<SlashCommand> {
        // shortcut: leaks the names once at startup; fine while skills are not reloaded.
        let leak = |s: &str| -> &'static str { Box::leak(s.to_owned().into_boxed_str()) };
        skills
            .iter()
            .map(|s| SlashCommand {
                name: leak(&s.name),
                description: leak(&s.description),
            })
            .collect()
    }
}

/// Suggestions for the current input; active only for a bare command token.
pub fn suggest<'a>(value: &str, skills: &'a [SlashCommand]) -> Vec<&'a SlashCommand> {
    if !is_command_token(value) {
        return Vec::new();
    }
    let typed = value[1..].to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .chain(skills)
        .filter(|c| c.name.starts_with(&typed))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(value: &str) -> Vec<&'static str> {
        suggest(value, &[]).iter().map(|c| c.name).collect()
    }

    #[test]
    fn shows_everything_for_a_bare_slash() {
        assert_eq!(names("/").len(), SLASH_COMMANDS.len());
    }

    #[test]
    fn filters_by_prefix_case_insensitively() {
        assert_eq!(names("/mo"), vec!["model"]);
        assert_eq!(names("/E"), vec!["effort", "exit"]);
    }

    #[test]
    fn deactivates_with_a_space_or_without_a_slash() {
        assert!(names("/model gpt").is_empty());
        assert!(names("model").is_empty());
        assert!(names("/zzz").is_empty());
    }
}
