//! Deciding what a run is worth remembering. Deliberately conservative: only
//! explicit, durable-sounding statements from the user (and, for the narrow
//! decision pattern, from the agent) qualify. Tool Results, reasoning and
//! ordinary requests stay in the conversation. Rules are ordered; the first
//! match wins, so a sentence is never filed twice.

use std::sync::LazyLock;

use regex::Regex;

use super::{Category, MIN_MEMORY_CHARS, NewMemory, content_key};
use crate::agent::ChatMessage;
use crate::security::secrets::detect_secrets;

/// Long sentences are prose, not knowledge.
const MAX_CANDIDATE_CHARS: usize = 240;
/// One run should not flood the store.
const MAX_CANDIDATES_PER_RUN: usize = 5;

static RULES: LazyLock<Vec<(Category, u8, Regex)>> = LazyLock::new(|| {
    [
        (
            Category::Fact,
            5,
            r"(?i)\b(remember (?:that|this|to)|save (?:this|that) (?:to|as|in) memory|add (?:this|that) to memory|keep this in mind)\b",
        ),
        (
            Category::Decision,
            5,
            r"(?i)\b(we(?:'ll| will| should| decided to)? (?:use|go with|adopt|stick with|keep)|let's use|decided|decision is|going with|instead of)\b",
        ),
        (Category::Preference, 4, r"(?i)\b(always|never|prefer|from now on|by default|don't|do not)\b"),
        (
            Category::Project,
            4,
            r"(?i)\b(convention|we use|the project uses|our (?:style|stack|setup|naming)|house style|standard here)\b",
        ),
        (
            Category::Architecture,
            4,
            r"(?i)\b(architecture|the (?:boundary|seam|layer) (?:is|between)|owns|ownership|pipeline)\b",
        ),
        (
            Category::Debugging,
            3,
            r"(?i)\b(root cause|the bug was|turned out|the issue was|the fix was|workaround)\b",
        ),
    ]
    .into_iter()
    .map(|(category, importance, pattern)| (category, importance, Regex::new(pattern).unwrap()))
    .collect()
});

/// Candidate sentences: one per line, skipping slash commands, questions,
/// and lines too short or too long to be knowledge.
fn sentences(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty() && !l.starts_with('/') && l.chars().count() <= MAX_CANDIDATE_CHARS
        })
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.ends_with('?') && l.chars().count() >= MIN_MEMORY_CHARS)
}

pub fn extract_candidates(messages: &[ChatMessage]) -> Vec<NewMemory> {
    let mut out: Vec<NewMemory> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for message in messages {
        // Only the agent's decisions are trusted, one notch lower.
        let agent_speaking = match message {
            ChatMessage::User { .. } => false,
            ChatMessage::Assistant(_) => true,
            ChatMessage::System { .. } | ChatMessage::Tool { .. } => continue,
        };
        for sentence in sentences(message.content()) {
            if out.len() >= MAX_CANDIDATES_PER_RUN {
                return out;
            }
            let rule = RULES
                .iter()
                .filter(|(category, _, _)| !agent_speaking || *category == Category::Decision)
                .find(|(_, _, pattern)| pattern.is_match(&sentence));
            let Some((category, importance, _)) = rule else {
                continue;
            };
            let key = content_key(&sentence);
            if !detect_secrets(&sentence).is_empty() || seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(NewMemory {
                content: sentence,
                category: *category,
                importance: if agent_speaking {
                    (importance - 1).max(1)
                } else {
                    *importance
                },
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AssistantMessage;

    fn user(text: &str) -> ChatMessage {
        ChatMessage::user(text)
    }

    fn agent(text: &str) -> ChatMessage {
        ChatMessage::Assistant(AssistantMessage {
            content: text.into(),
            tool_calls: vec![],
        })
    }

    fn summary(messages: &[ChatMessage]) -> Vec<(String, Category, u8)> {
        extract_candidates(messages)
            .into_iter()
            .map(|c| (c.content, c.category, c.importance))
            .collect()
    }

    #[test]
    fn files_each_kind_of_statement() {
        let got = summary(&[user(
            "Remember that staging deploys on Fridays\nWe will use sqlite for tests\nAlways run the linter first\nThe project uses a monorepo layout\nThe pipeline owns retries\nThe root cause was a stale cache",
        )]);
        let categories: Vec<Category> = got.iter().map(|(_, c, _)| *c).collect();
        assert_eq!(
            categories,
            vec![
                Category::Fact,
                Category::Decision,
                Category::Preference,
                Category::Project,
                Category::Architecture
            ],
            "capped at five per run"
        );
        assert_eq!(
            got[0],
            (
                "Remember that staging deploys on Fridays".into(),
                Category::Fact,
                5
            )
        );
    }

    #[test]
    fn trusts_only_agent_decisions_at_lower_importance() {
        let got = summary(&[agent(
            "We will use bcrypt for hashing.\nI always double check things.",
        )]);
        assert_eq!(
            got,
            vec![(
                "We will use bcrypt for hashing.".into(),
                Category::Decision,
                4
            )]
        );
    }

    #[test]
    fn ignores_noise_secrets_and_repeats() {
        let got = summary(&[
            ChatMessage::Tool {
                tool_call_id: "c".into(),
                content: "we always use tabs here".into(),
            },
            ChatMessage::system("we always use tabs here"),
            user("should we always use tabs?\n/always do it\nnever\nwe always use   tabs, ok"),
            user("we always use tabs, ok\nalways use api_key = abcdef123456"),
        ]);
        assert_eq!(
            got,
            vec![("we always use tabs, ok".into(), Category::Preference, 4)]
        );
    }
}
