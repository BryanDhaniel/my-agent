//! Compaction: older Turn Groups are replaced by a structured, recoverable
//! summary instead of being deleted. The summarizer is rule-based and
//! deterministic: no model call.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::agent::ChatMessage;

/// Cap per list so a long session cannot grow a summary without bound.
const MAX_LIST_ITEMS: usize = 12;
const TASK_MAX_CHARS: usize = 240;
const LINE_MAX_CHARS: usize = 160;

/// Serialized in the session log with the same camelCase shape the
/// TypeScript app writes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Summary {
    /// What the agent is currently trying to do.
    pub task: String,
    pub decisions: Vec<String>,
    pub important_facts: Vec<String>,
    pub completed_actions: Vec<String>,
    pub pending_actions: Vec<String>,
    pub discovered_issues: Vec<String>,
    pub relevant_files: Vec<String>,
    /// Leading conversation messages (system messages excluded) replaced.
    pub covered_messages: usize,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.task.is_empty() && self.lists().iter().all(|(_, values)| values.is_empty())
    }

    fn lists(&self) -> [(&'static str, &Vec<String>); 6] {
        [
            ("Decisions", &self.decisions),
            ("Facts", &self.important_facts),
            ("Completed", &self.completed_actions),
            ("Pending", &self.pending_actions),
            ("Issues", &self.discovered_issues),
            ("Files", &self.relevant_files),
        ]
    }

    /// The system-level text the model sees.
    pub fn render(&self) -> String {
        let mut lines = vec!["## Earlier in this session (compacted)".to_string()];
        if !self.task.is_empty() {
            lines.push(format!("Task: {}", self.task));
        }
        for (label, values) in self.lists() {
            if !values.is_empty() {
                lines.push(format!("{label}:"));
                lines.extend(values.iter().map(|v| format!("- {v}")));
            }
        }
        lines.join("\n")
    }

    /// Fold `self` (newer) over `previous`: newer wins for the task, lists
    /// are unioned newest-first, deduped and capped, so a fact found twenty
    /// turns ago survives a second compaction.
    pub fn merged_over(self, previous: Option<&Summary>) -> Summary {
        let Some(prev) = previous else { return self };
        Summary {
            task: if self.task.is_empty() {
                prev.task.clone()
            } else {
                self.task
            },
            decisions: union(self.decisions, &prev.decisions),
            important_facts: union(self.important_facts, &prev.important_facts),
            completed_actions: union(self.completed_actions, &prev.completed_actions),
            pending_actions: union(self.pending_actions, &prev.pending_actions),
            discovered_issues: union(self.discovered_issues, &prev.discovered_issues),
            relevant_files: union(self.relevant_files, &prev.relevant_files),
            covered_messages: self.covered_messages.max(prev.covered_messages),
        }
    }
}

fn union(next: Vec<String>, previous: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in next.iter().chain(previous) {
        let value = value.trim();
        if !value.is_empty() && !out.iter().any(|o| o == value) {
            out.push(value.to_string());
            if out.len() >= MAX_LIST_ITEMS {
                break;
            }
        }
    }
    out
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

static CONVENTION: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(always|never|must|prefer|convention|by convention|we use|we don't|standard|rule)\b")
});
static DECISION: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(we(?:'ll| will| should)? (?:use|go with|choose|chose|adopt)|decided|decision|let's use|switch(?:ed|ing)? to|instead of|going with)\b",
    )
});
static PENDING: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(next|todo|remaining|still need|will now|need to|before we)\b"));
static ERROR: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(error|failed|denied|cannot|could not|not found|exception)\b"));
static URL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)[a-z][a-z0-9+.-]*://\S+"));
static PATH_LIKE: LazyLock<Regex> = LazyLock::new(|| re(r"[\w.@-]+(?:/[\w.@-]+)+"));
static HAS_EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.[A-Za-z0-9]{1,6}$"));

/// File-looking tokens in free text. Deliberately loose: one extra path is
/// cheaper than missing the file under discussion.
pub fn extract_file_paths(text: &str) -> Vec<String> {
    let without_urls = URL.replace_all(text, " ");
    let mut out: Vec<String> = Vec::new();
    for m in PATH_LIKE.find_iter(&without_urls) {
        let path = m.as_str();
        if HAS_EXTENSION.is_match(path) && !out.iter().any(|o| o == path) {
            out.push(path.to_string());
        }
    }
    out
}

fn trim(text: &str, max: usize) -> String {
    let value = text.trim();
    match crate::agent::truncate_chars(value, max - 1) {
        Some(cut) if value.chars().count() > max => format!("{cut}…"),
        _ => value.to_string(),
    }
}

fn push(list: &mut Vec<String>, value: &str) {
    let value = trim(value, LINE_MAX_CHARS);
    if !value.is_empty() && !list.contains(&value) {
        list.push(value);
    }
}

fn notable_lines<'a>(text: &'a str, pattern: &'a Regex) -> impl Iterator<Item = &'a str> {
    text.lines().map(str::trim).filter(move |l| {
        !l.is_empty() && l.chars().count() <= LINE_MAX_CHARS && pattern.is_match(l)
    })
}

/// `name(primary arg)` for a tool call, for the completed-actions list.
fn describe_call(name: &str, arguments: &str) -> String {
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let primary = ["path", "command", "pattern", "query"]
        .iter()
        .find_map(|k| args[k].as_str())
        .map(|s| trim(s, 80))
        .unwrap_or_default();
    trim(&format!("{name}({primary})"), LINE_MAX_CHARS)
}

/// Lift out what survives a context reset: the task, decisions, stated
/// conventions, actions taken and errors hit.
pub fn summarize(messages: &[ChatMessage], previous: Option<&Summary>) -> Summary {
    let mut s = Summary::default();
    for message in messages {
        match message {
            ChatMessage::User { content } => {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    s.task = trim(trimmed, TASK_MAX_CHARS);
                }
                for line in notable_lines(trimmed, &CONVENTION) {
                    push(&mut s.important_facts, line);
                }
            }
            ChatMessage::Assistant(message) => {
                for line in notable_lines(&message.content, &DECISION) {
                    push(&mut s.decisions, line);
                }
                for line in notable_lines(&message.content, &PENDING) {
                    push(&mut s.pending_actions, line);
                }
                for call in &message.tool_calls {
                    push(
                        &mut s.completed_actions,
                        &describe_call(&call.name, &call.arguments),
                    );
                }
            }
            ChatMessage::Tool { content, .. } => {
                let first = content.trim();
                if !first.is_empty() && ERROR.is_match(first) {
                    push(
                        &mut s.discovered_issues,
                        first.lines().next().unwrap_or_default(),
                    );
                }
                for file in extract_file_paths(content) {
                    push(&mut s.relevant_files, &file);
                }
            }
            ChatMessage::System { .. } => {}
        }
    }
    s.merged_over(previous)
}

/// How many leading Turn Groups to summarize, given each group's token cost
/// (oldest first). Walks newest → oldest keeping groups while they fit
/// `target`, always keeping the newest `protected` and always leaving at
/// least one group to summarize. `None` when there is nothing to compact.
pub fn plan_compaction(group_tokens: &[usize], target: usize, protected: usize) -> Option<usize> {
    let total = group_tokens.len();
    if total < 2 {
        return None;
    }
    let (mut used, mut keep) = (0, 0);
    for &cost in group_tokens.iter().rev() {
        if keep >= protected.max(1) && used + cost > target {
            break;
        }
        if keep >= total - 1 {
            break;
        }
        used += cost;
        keep += 1;
    }
    (keep > 0).then_some(total - keep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AssistantMessage, ToolCallRequest};

    fn assistant(content: &str, calls: &[(&str, &str)]) -> ChatMessage {
        ChatMessage::Assistant(AssistantMessage {
            content: content.into(),
            tool_calls: calls
                .iter()
                .map(|(name, args)| ToolCallRequest {
                    id: "c".into(),
                    name: name.to_string(),
                    arguments: args.to_string(),
                    thought_signature: None,
                })
                .collect(),
        })
    }

    fn tool(content: &str) -> ChatMessage {
        ChatMessage::Tool {
            tool_call_id: "c".into(),
            content: content.into(),
        }
    }

    #[test]
    fn extracts_what_survives_a_reset() {
        let s = summarize(
            &[
                ChatMessage::user("fix the login bug\nwe always use tabs"),
                assistant(
                    "We will use bcrypt instead of md5.\nNext I need to update tests.",
                    &[("read_file", r#"{"path":"src/auth.ts"}"#)],
                ),
                tool("Error: file not found: src/auth.ts\nmore"),
                tool("ok src/login/form.tsx and https://x.dev/a.js"),
                ChatMessage::user("now the signup page"),
            ],
            None,
        );
        assert_eq!(s.task, "now the signup page");
        assert_eq!(s.important_facts, vec!["we always use tabs"]);
        assert_eq!(s.decisions, vec!["We will use bcrypt instead of md5."]);
        assert_eq!(s.pending_actions, vec!["Next I need to update tests."]);
        assert_eq!(s.completed_actions, vec!["read_file(src/auth.ts)"]);
        assert_eq!(
            s.discovered_issues,
            vec!["Error: file not found: src/auth.ts"]
        );
        assert_eq!(s.relevant_files, vec!["src/auth.ts", "src/login/form.tsx"]);
    }

    #[test]
    fn merging_keeps_older_findings_and_caps_lists() {
        let old = Summary {
            task: "old task".into(),
            decisions: vec!["keep me".into()],
            covered_messages: 4,
            ..Default::default()
        };
        let new = Summary {
            decisions: (0..20)
                .map(|i| format!("d{i}"))
                .chain(["d0".into()])
                .collect(),
            ..Default::default()
        };
        let merged = new.merged_over(Some(&old));
        assert_eq!(merged.task, "old task");
        assert_eq!(merged.decisions.len(), MAX_LIST_ITEMS);
        assert_eq!(merged.covered_messages, 4);
        assert!(!merged.is_empty());
        assert!(Summary::default().is_empty());
    }

    #[test]
    fn renders_populated_sections_only() {
        let s = Summary {
            task: "t".into(),
            relevant_files: vec!["a.rs".into()],
            ..Default::default()
        };
        assert_eq!(
            s.render(),
            "## Earlier in this session (compacted)\nTask: t\nFiles:\n- a.rs"
        );
    }

    #[test]
    fn plans_compaction() {
        assert_eq!(plan_compaction(&[10], 100, 2), None, "a single group");
        assert_eq!(
            plan_compaction(&[10, 10, 10, 10], 1_000, 2),
            Some(1),
            "leave one to summarize"
        );
        assert_eq!(
            plan_compaction(&[50, 50, 50, 50], 60, 1),
            Some(3),
            "tight budget"
        );
        assert_eq!(plan_compaction(&[50, 50, 50, 50], 120, 1), Some(2));
        assert_eq!(
            plan_compaction(&[500, 500, 500], 10, 2),
            Some(1),
            "protected overflow"
        );
    }
}
