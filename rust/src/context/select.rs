//! Deterministic priority selection. Every candidate for a request is an
//! Item with a numeric priority; selection is a stable sort by priority
//! (descending) then a greedy fill, so the same context always produces the
//! same request:
//!
//!   system instructions > compacted summary > active task > skills >
//!   memories >
//!   newest Turn Group … oldest
//!
//! A Turn Group is never split: a Tool Result stays with its Tool Call.

use crate::agent::ChatMessage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    System,
    Summary,
    Task,
    Skill,
    Memory,
    Conversation,
}

impl Kind {
    pub fn base_priority(self) -> u32 {
        match self {
            Self::System => 1_000,
            Self::Summary => 950,
            Self::Task => 900,
            Self::Skill => 800,
            Self::Memory => 700,
            Self::Conversation => CONVERSATION_PRIORITY_NEWEST,
        }
    }
}

const CONVERSATION_PRIORITY_NEWEST: u32 = 500;
const CONVERSATION_PRIORITY_OLDEST: u32 = 100;

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub priority: u32,
    pub tokens: usize,
    pub messages: Vec<ChatMessage>,
    /// False for items that must survive even an exhausted budget.
    pub droppable: bool,
}

/// Rough token estimate: ~4 characters per token for English/code mixtures.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

pub fn tokens_of(messages: &[ChatMessage]) -> usize {
    messages.iter().map(|m| estimate_tokens(m.content())).sum()
}

/// Turn Groups: a user message plus every assistant/tool message it
/// triggered. Leading non-user messages form a group of their own.
pub fn split_into_groups(messages: &[ChatMessage]) -> Vec<&[ChatMessage]> {
    let mut starts: Vec<usize> = (0..messages.len())
        .filter(|&i| i == 0 || matches!(messages[i], ChatMessage::User { .. }))
        .collect();
    starts.push(messages.len());
    starts.windows(2).map(|w| &messages[w[0]..w[1]]).collect()
}

/// Priority for a Turn Group `age` groups back from the newest (0 = newest):
/// linear decay from 500 down to 100 for the oldest.
pub fn conversation_priority(age: usize, total: usize) -> u32 {
    if total <= 1 {
        return CONVERSATION_PRIORITY_NEWEST;
    }
    let t = age.min(total - 1) as f64 / (total - 1) as f64;
    let span = (CONVERSATION_PRIORITY_NEWEST - CONVERSATION_PRIORITY_OLDEST) as f64;
    (CONVERSATION_PRIORITY_NEWEST as f64 - span * t).round() as u32
}

/// Greedy fill in priority order. Each item is capped by its kind's ceiling
/// and by what input is left; `shrink` may cut an oversized item to fit.
/// Non-droppable items survive an exhausted budget; the rest drop whole.
/// Kept items come back in their original (canonical) order.
pub fn select(
    items: Vec<Item>,
    input: usize,
    cap_for: impl Fn(Kind) -> usize,
    shrink: impl Fn(&Item, usize) -> Option<Item>,
) -> Vec<Item> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(items[i].priority)); // stable
    let mut kept: Vec<Option<Item>> = vec![None; items.len()];
    let mut remaining = input;

    for i in order {
        let item = &items[i];
        let limit = cap_for(item.kind).min(input).min(remaining);
        let candidate = if item.tokens > limit {
            shrink(item, limit).or_else(|| (!item.droppable).then(|| item.clone()))
        } else {
            Some(item.clone())
        };
        if let Some(candidate) = candidate {
            remaining = remaining.saturating_sub(candidate.tokens);
            kept[i] = Some(candidate);
        }
    }
    kept.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, kind: Kind, priority: u32, tokens: usize, droppable: bool) -> Item {
        Item {
            kind,
            priority,
            tokens,
            messages: vec![ChatMessage::system(id)],
            droppable,
        }
    }

    fn ids(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.messages[0].content()).collect()
    }

    #[test]
    fn groups_a_user_message_with_what_it_triggered() {
        let msgs = vec![
            ChatMessage::system("s"),
            ChatMessage::user("a"),
            ChatMessage::Tool {
                tool_call_id: "1".into(),
                content: "t".into(),
            },
            ChatMessage::user("b"),
        ];
        let sizes: Vec<usize> = split_into_groups(&msgs).iter().map(|g| g.len()).collect();
        assert_eq!(sizes, vec![1, 2, 1]);
        assert!(split_into_groups(&[]).is_empty());
    }

    #[test]
    fn conversation_priority_decays_linearly() {
        assert_eq!(conversation_priority(0, 5), 500);
        assert_eq!(conversation_priority(4, 5), 100);
        assert_eq!(conversation_priority(2, 5), 300);
        assert_eq!(conversation_priority(9, 5), 100, "clamped");
        assert_eq!(conversation_priority(0, 1), 500);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn fills_by_priority_and_re_emits_in_canonical_order() {
        let items = vec![
            item("old", Kind::Conversation, 100, 40, true),
            item("sys", Kind::System, 1_000, 30, false),
            item("new", Kind::Conversation, 500, 40, true),
        ];
        let kept = select(items, 75, |_| usize::MAX, |_, _| None);
        assert_eq!(ids(&kept), vec!["sys", "new"]);
    }

    #[test]
    fn non_droppable_items_survive_and_caps_apply_per_kind() {
        let items = vec![
            item("sys", Kind::System, 1_000, 500, false),
            item("mem", Kind::Memory, 700, 20, true),
            item("conv", Kind::Conversation, 500, 10, true),
        ];
        let cap = |k| if k == Kind::Memory { 10 } else { usize::MAX };
        let kept = select(items, 100, cap, |_, _| None);
        assert_eq!(
            ids(&kept),
            vec!["sys"],
            "memory over its cap; nothing left for conv"
        );
    }

    #[test]
    fn shrink_rescues_an_oversized_item() {
        let items = vec![item("big", Kind::Conversation, 500, 100, true)];
        let kept = select(
            items,
            50,
            |_| usize::MAX,
            |i, cap| {
                Some(Item {
                    tokens: cap,
                    ..i.clone()
                })
            },
        );
        assert_eq!(kept[0].tokens, 50);
    }
}
