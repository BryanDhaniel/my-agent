//! ContextManager: decides what the LLM sees for one request. It owns no
//! conversation: callers hand it the history, it adds the non-persisted
//! sources (active task, recalled memories, compaction summary) and returns
//! a message list that fits the model's context window.

mod select;
mod summary;

use crate::agent::ChatMessage;
use select::{
    Item, Kind, conversation_priority, estimate_tokens, select, split_into_groups, tokens_of,
};
pub use summary::Summary;

const DEFAULT_MAX_TOKENS: usize = 96_000;
const DEFAULT_RESERVED_OUTPUT_TOKENS: usize = 8_000;
const SYSTEM_SHARE: f64 = 0.15;
const SKILL_SHARE: f64 = 0.1;
const MEMORY_SHARE: f64 = 0.1;
/// The system share is split between instruction kinds so they cannot
/// crowd out the conversation together.
const SYSTEM_SPLIT: f64 = 0.5;
const SUMMARY_SPLIT: f64 = 0.2;
const TASK_SPLIT: f64 = 0.15;
/// Fraction of the conversation budget that triggers compaction.
const COMPACT_THRESHOLD: f64 = 0.9;
/// Share of the conversation budget a compacted context aims for.
const KEEP_SHARE: f64 = 0.5;
/// Newest Turn Groups compaction always keeps.
const PROTECTED_GROUPS: usize = 2;
/// Below this a truncated Tool Result carries no signal, so drop it instead.
const MIN_TOOL_RESULT_CHARS: usize = 200;
/// Room for the `\n…[truncated N chars]…\n` marker.
const TRUNCATION_MARKER_RESERVE: usize = 32;

/// Token split of one request. Section shares are ceilings, not
/// reservations: whatever a section leaves unused goes to the conversation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// Tokens available for input: the window minus the reply reservation.
    pub input: usize,
    pub system: usize,
    pub skills: usize,
    pub memory: usize,
    pub conversation: usize,
}

impl Budget {
    pub fn new(max_tokens: usize, reserved_output: usize) -> Self {
        let input = max_tokens.saturating_sub(reserved_output);
        let system = (input as f64 * SYSTEM_SHARE) as usize;
        let skills = (input as f64 * SKILL_SHARE) as usize;
        let memory = (input as f64 * MEMORY_SHARE) as usize;
        Self {
            input,
            system,
            skills,
            memory,
            conversation: (input - system - skills - memory).max(1),
        }
    }

    fn cap(&self, kind: Kind) -> usize {
        let share = |split: f64| (self.system as f64 * split) as usize;
        match kind {
            Kind::System => share(SYSTEM_SPLIT),
            Kind::Summary => share(SUMMARY_SPLIT),
            Kind::Task => share(TASK_SPLIT),
            Kind::Skill => self.skills,
            Kind::Memory => self.memory,
            // Selected last, so it gets exactly what the others left.
            Kind::Conversation => self.input,
        }
    }
}

/// A recalled memory, offered for one request.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryContext {
    pub content: String,
    pub category: &'static str,
}

#[derive(Debug)]
pub struct ContextManager {
    budget: Budget,
    task: Option<String>,
    /// Active skills: they last for the conversation, not just one run.
    skills: Vec<(String, String)>,
    memories: Vec<MemoryContext>,
    summary: Option<Summary>,
}

impl Default for ContextManager {
    fn default() -> Self {
        Self::new(Budget::new(
            DEFAULT_MAX_TOKENS,
            DEFAULT_RESERVED_OUTPUT_TOKENS,
        ))
    }
}

impl ContextManager {
    pub fn new(budget: Budget) -> Self {
        Self {
            budget,
            task: None,
            skills: Vec::new(),
            memories: Vec::new(),
            summary: None,
        }
    }

    /// Activate a skill for the rest of the conversation (replacing an
    /// earlier activation of the same name).
    pub fn add_skill(&mut self, name: &str, instructions: &str) {
        self.skills.retain(|(n, _)| n != name);
        self.skills.push((name.into(), instructions.into()));
    }

    /// The per-run sources: what the agent is working on and what it recalled.
    pub fn set_run_context(&mut self, task: &str, memories: Vec<MemoryContext>) {
        let task = task.trim();
        self.task = (!task.is_empty()).then(|| task.to_string());
        self.memories = memories
            .into_iter()
            .filter(|m| !m.content.trim().is_empty())
            .collect();
    }

    /// Switch conversations: keep only the summary `summary` carried (if
    /// any), dropping the per-run sources.
    pub fn restore(&mut self, summary: Option<Summary>) {
        *self = Self {
            summary,
            ..Self::new(self.budget)
        };
    }

    pub fn summary(&self) -> Option<&Summary> {
        self.summary.as_ref()
    }

    /// True when the live conversation has outgrown its budget.
    pub fn needs_compaction(&self, history: &[ChatMessage]) -> bool {
        tokens_of(&self.conversation(history)) as f64
            > self.budget.conversation as f64 * COMPACT_THRESHOLD
    }

    /// Fold the older Turn Groups into the summary. The history itself is
    /// untouched: only the window read from it moves. Returns how many
    /// conversation messages the summary now covers.
    pub fn compact(&mut self, history: &[ChatMessage]) -> Option<usize> {
        let live = self.conversation(history);
        let groups = split_into_groups(&live);
        let costs: Vec<usize> = groups.iter().map(|g| tokens_of(g)).collect();
        let target = ((self.budget.conversation as f64 * KEEP_SHARE) as usize).max(1);
        let summarized_groups = summary::plan_compaction(&costs, target, PROTECTED_GROUPS)?;
        let summarized: Vec<ChatMessage> = groups[..summarized_groups].concat();

        let covered = self.summary.as_ref().map_or(0, |s| s.covered_messages) + summarized.len();
        let next = summary::summarize(&summarized, self.summary.as_ref());
        self.summary = Some(Summary {
            covered_messages: covered,
            ..next
        });
        Some(covered)
    }

    /// The request: everything registered, trimmed to the budget.
    pub fn build(&self, history: &[ChatMessage]) -> Vec<ChatMessage> {
        let budget = self.budget;
        select(self.items(history), budget.input, |k| budget.cap(k), shrink)
            .into_iter()
            .flat_map(|item| item.messages)
            .collect()
    }

    /// Conversation messages the summary has not replaced yet.
    fn conversation(&self, history: &[ChatMessage]) -> Vec<ChatMessage> {
        let covered = self.summary.as_ref().map_or(0, |s| s.covered_messages);
        history
            .iter()
            .filter(|m| !matches!(m, ChatMessage::System { .. }))
            .skip(covered)
            .cloned()
            .collect()
    }

    fn items(&self, history: &[ChatMessage]) -> Vec<Item> {
        let mut items = Vec::new();
        let mut instruction = |kind: Kind, text: String| {
            items.push(Item {
                kind,
                priority: kind.base_priority(),
                tokens: estimate_tokens(&text),
                messages: vec![ChatMessage::system(text)],
                droppable: matches!(kind, Kind::Skill | Kind::Memory),
            })
        };

        let system: Vec<&str> = history
            .iter()
            .filter(|m| matches!(m, ChatMessage::System { .. }))
            .map(ChatMessage::content)
            .filter(|c| !c.trim().is_empty())
            .collect();
        if !system.is_empty() {
            instruction(Kind::System, system.join("\n\n"));
        }
        if let Some(summary) = self.summary.as_ref().filter(|s| !s.is_empty()) {
            instruction(Kind::Summary, summary.render());
        }
        if let Some(task) = &self.task {
            instruction(Kind::Task, format!("## Active task\n{task}"));
        }
        for (name, instructions) in &self.skills {
            instruction(Kind::Skill, format!("## Skill: {name}\n\n{instructions}"));
        }
        for memory in &self.memories {
            instruction(Kind::Memory, render_memory(memory));
        }

        let live = self.conversation(history);
        let groups = split_into_groups(&live);
        for (index, group) in groups.iter().enumerate() {
            let age = groups.len() - 1 - index;
            items.push(Item {
                kind: Kind::Conversation,
                priority: conversation_priority(age, groups.len()),
                tokens: tokens_of(group),
                messages: group.to_vec(),
                // Dropping the newest group would lose what the user just asked.
                droppable: age != 0,
            });
        }
        items
    }
}

fn render_memory(memory: &MemoryContext) -> String {
    format!("- ({}) {}", memory.category, memory.content)
}

/// Fit an oversized Turn Group by truncating its Tool Results.
fn shrink(item: &Item, cap: usize) -> Option<Item> {
    if item.kind != Kind::Conversation {
        return None;
    }
    let is_tool = |m: &ChatMessage| matches!(m, ChatMessage::Tool { .. });
    let tool_count = item.messages.iter().filter(|m| is_tool(m)).count();
    let other: usize = item
        .messages
        .iter()
        .filter(|m| !is_tool(m))
        .map(|m| estimate_tokens(m.content()))
        .sum();
    if tool_count == 0 || other > cap {
        return None;
    }
    let per_tool_chars = (cap - other) / tool_count * 4;
    if per_tool_chars < MIN_TOOL_RESULT_CHARS {
        return None;
    }
    let messages: Vec<ChatMessage> = item
        .messages
        .iter()
        .map(|m| match m {
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => ChatMessage::Tool {
                tool_call_id: tool_call_id.clone(),
                content: truncate_middle(content, per_tool_chars),
            },
            other => other.clone(),
        })
        .collect();
    let tokens = tokens_of(&messages);
    (tokens <= cap).then(|| Item {
        messages,
        tokens,
        ..item.clone()
    })
}

/// Keep the head and tail of a Tool Result; the middle is usually filler.
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let body = max_chars.saturating_sub(TRUNCATION_MARKER_RESERVE);
    if body == 0 {
        return chars[..max_chars].iter().collect();
    }
    let head = body * 3 / 5;
    let tail = body - head;
    let dropped = chars.len() - head - tail;
    let head: String = chars[..head].iter().collect();
    let tail: String = chars[chars.len() - tail..].iter().collect();
    format!("{head}\n…[truncated {dropped} chars]…\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AssistantMessage, ToolCallRequest};

    fn turn(user: &str, tool_output: &str) -> Vec<ChatMessage> {
        vec![
            ChatMessage::user(user),
            ChatMessage::Assistant(AssistantMessage {
                content: String::new(),
                tool_calls: vec![ToolCallRequest {
                    id: "c".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.rs"}"#.into(),
                    thought_signature: None,
                }],
            }),
            ChatMessage::Tool {
                tool_call_id: "c".into(),
                content: tool_output.into(),
            },
        ]
    }

    fn texts(messages: &[ChatMessage]) -> Vec<&str> {
        messages.iter().map(ChatMessage::content).collect()
    }

    /// A tiny window: 1,000 input tokens → 150 system, 100 skills, 100 memory,
    /// 650 conversation.
    fn small() -> ContextManager {
        ContextManager::new(Budget::new(1_100, 100))
    }

    #[test]
    fn budget_reserves_output_and_gives_the_rest_to_the_conversation() {
        let b = Budget::new(1_100, 100);
        assert_eq!(
            b,
            Budget {
                input: 1_000,
                system: 150,
                skills: 100,
                memory: 100,
                conversation: 650
            }
        );
        assert_eq!(
            Budget::new(10, 50).input,
            0,
            "never reserves more than the window"
        );
        assert_eq!(b.cap(Kind::System), 75);
        assert_eq!(b.cap(Kind::Conversation), 1_000);
    }

    #[test]
    fn keeps_everything_under_budget_with_task_and_memories_first() {
        let mut cm = small();
        cm.set_run_context(
            "do x",
            vec![MemoryContext {
                content: "tabs".into(),
                category: "preference",
            }],
        );
        let mut history = vec![ChatMessage::system("sys")];
        history.extend(turn("do x", "ok"));
        let built = cm.build(&history);
        assert_eq!(
            texts(&built)[..3],
            ["sys", "## Active task\ndo x", "- (preference) tabs"]
        );
        assert_eq!(built.len(), 6);
    }

    #[test]
    fn drops_oldest_groups_whole_and_keeps_the_newest() {
        let cm = small();
        let mut history = vec![ChatMessage::system("sys")];
        for i in 0..4 {
            history.extend(turn(&format!("turn {i}"), &"x".repeat(1_300)));
        }
        let built = cm.build(&history);
        let users: Vec<&str> = built
            .iter()
            .filter(|m| matches!(m, ChatMessage::User { .. }))
            .map(ChatMessage::content)
            .collect();
        assert_eq!(users, vec!["turn 1", "turn 2", "turn 3"]);
        assert_eq!(built.len(), 1 + 3 * 3, "no tool result split from its call");
    }

    #[test]
    fn truncates_an_oversized_tool_result_instead_of_dropping_the_turn() {
        let cm = small();
        let built = cm.build(&turn("read it", &"y".repeat(10_000)));
        let tool = built.last().unwrap().content();
        assert!(tool.contains("…[truncated"), "{}", tool.len());
        assert!(estimate_tokens(tool) <= 1_000);
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let text: String = ('a'..='z').cycle().take(500).collect();
        let cut = truncate_middle(&text, 100);
        assert!(cut.starts_with("abcdef") && cut.ends_with(&text[text.len() - 10..]));
        assert!(cut.chars().count() <= 100);
        assert_eq!(truncate_middle("short", 100), "short");
    }

    #[test]
    fn compaction_summarizes_older_turns_and_folds_repeated_passes() {
        let mut cm = small();
        let mut history = vec![ChatMessage::system("sys")];
        for i in 0..6 {
            history.extend(turn(&format!("we always use rule {i}"), &"z".repeat(800)));
        }
        assert!(cm.needs_compaction(&history));
        let covered = cm.compact(&history).unwrap();
        assert_eq!(covered % 3, 0, "whole groups only");
        assert!(!cm.needs_compaction(&history));

        let built = cm.build(&history);
        let summary = built[1].content();
        assert!(
            summary.starts_with("## Earlier in this session (compacted)"),
            "{summary}"
        );
        assert!(summary.contains("we always use rule 0"));
        assert_eq!(
            built
                .iter()
                .filter(|m| matches!(m, ChatMessage::User { .. }))
                .count(),
            6 - covered / 3
        );

        for i in 6..10 {
            history.extend(turn(&format!("more {i}"), &"z".repeat(800)));
        }
        let again = cm.compact(&history).unwrap();
        assert!(again > covered);
        assert!(
            cm.build(&history)[1]
                .content()
                .contains("we always use rule 0"),
            "earlier facts survive"
        );

        cm.restore(None);
        assert!(
            cm.build(&history)
                .iter()
                .all(|m| !m.content().contains("compacted"))
        );
    }

    #[test]
    fn a_single_turn_group_is_never_compacted() {
        let mut cm = small();
        assert_eq!(cm.compact(&turn("one", &"z".repeat(9_000))), None);
    }
}
