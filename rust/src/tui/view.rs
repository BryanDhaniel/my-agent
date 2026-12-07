//! Pure view state for the conversation surface, derived from AgentEvents.
//! No terminal, no side effects: events in, state out.

use serde_json::Value;

use crate::agent::ChatMessage;
use crate::runtime::AgentEvent;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToolStatus {
    Running,
    Done,
    Denied,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolView {
    pub call_id: String,
    pub tool_name: String,
    pub status: ToolStatus,
    /// Short summary of the request, then ` · result` once it finishes.
    pub detail: String,
    /// Full Tool Result text, kept for verbose expansion.
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PanelRow {
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ViewEntry {
    Message {
        role: Role,
        content: String,
    },
    /// Local (non-provider) message, shown as a gray line.
    Notice(String),
    Tool(ToolView),
    /// A titled list: the answer to "show me the set of X".
    Panel {
        title: String,
        rows: Vec<PanelRow>,
    },
}

#[derive(Debug, Default)]
pub struct ChatViewState {
    pub entries: Vec<ViewEntry>,
    pub live_text: String,
    pub error: Option<String>,
}

impl ChatViewState {
    pub fn reduce(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TextDelta(delta) => self.live_text.push_str(delta),
            AgentEvent::AssistantMessage(message) => {
                self.live_text.clear();
                // A tool-only turn has nothing to say; mixed turns still show their text.
                if message.tool_calls.is_empty() || !message.content.trim().is_empty() {
                    self.entries.push(ViewEntry::Message {
                        role: Role::Assistant,
                        content: message.content.clone(),
                    });
                }
            }
            AgentEvent::ToolStart {
                call_id,
                tool_name,
                args_json,
            } => {
                self.entries.push(ViewEntry::Tool(ToolView {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    status: ToolStatus::Running,
                    detail: describe_tool_call(args_json),
                    output: None,
                }));
            }
            AgentEvent::ToolDenied {
                call_id, reason, ..
            } => {
                if let Some(tool) = self.tool_mut(call_id) {
                    tool.status = ToolStatus::Denied;
                    tool.detail = format!("{} · denied ({reason})", tool.detail);
                }
            }
            AgentEvent::ToolResult {
                call_id, output, ..
            } => {
                if let Some(tool) = self.tool_mut(call_id) {
                    // A blocked call still reports a result (the model must see
                    // why), but it must not be presented as a success.
                    if tool.status != ToolStatus::Denied {
                        tool.status = ToolStatus::Done;
                        tool.detail = format!("{} · {}", tool.detail, first_line_summary(output));
                    }
                    tool.output = Some(output.clone());
                }
            }
            AgentEvent::Error(error) => self.error = Some(error.clone()),
            AgentEvent::Notice(text) => self.notice(text.clone()),
            _ => {}
        }
    }

    pub fn push_user(&mut self, content: &str) {
        self.entries.push(ViewEntry::Message {
            role: Role::User,
            content: content.into(),
        });
    }

    /// Show a saved conversation: its user and assistant prose.
    pub fn replay(&mut self, messages: &[ChatMessage]) {
        for message in messages {
            let role = match message {
                ChatMessage::User { .. } => Role::User,
                ChatMessage::Assistant(_) => Role::Assistant,
                _ => continue,
            };
            if !message.content().trim().is_empty() {
                self.entries.push(ViewEntry::Message {
                    role,
                    content: message.content().into(),
                });
            }
        }
    }

    pub fn notice(&mut self, text: impl Into<String>) {
        self.entries.push(ViewEntry::Notice(text.into()));
    }

    pub fn panel(&mut self, title: &str, rows: Vec<PanelRow>) {
        self.entries.push(ViewEntry::Panel {
            title: title.into(),
            rows,
        });
    }

    fn tool_mut(&mut self, call_id: &str) -> Option<&mut ToolView> {
        self.entries.iter_mut().rev().find_map(|e| match e {
            ViewEntry::Tool(t) if t.call_id == call_id => Some(t),
            _ => None,
        })
    }
}

/// Keep `limit` chars, replacing the tail with `…` when cut.
pub(super) fn ellipsize(text: &str, limit: usize) -> String {
    if text.chars().count() > limit {
        format!("{}…", text.chars().take(limit - 3).collect::<String>())
    } else {
        text.to_string()
    }
}

/// One-line description of the requested action, from its JSON arguments.
fn describe_tool_call(args_json: &str) -> String {
    let raw = if args_json.is_empty() {
        "{}"
    } else {
        args_json
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return args_json.chars().take(60).collect();
    };
    let primary = ["path", "command", "pattern"]
        .iter()
        .find_map(|k| parsed[k].as_str());
    match primary {
        Some(text) => ellipsize(text, 60),
        None => parsed.to_string().chars().take(60).collect(),
    }
}

fn first_line_summary(output: &str) -> String {
    ellipsize(output.split('\n').next().unwrap_or(""), 80)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AssistantMessage, ToolCallRequest};

    fn start(id: &str, name: &str, args: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            call_id: id.into(),
            tool_name: name.into(),
            args_json: args.into(),
        }
    }

    fn result(id: &str, output: &str) -> AgentEvent {
        AgentEvent::ToolResult {
            call_id: id.into(),
            tool_name: "t".into(),
            output: output.into(),
        }
    }

    fn tool(state: &ChatViewState) -> &ToolView {
        match state.entries.last() {
            Some(ViewEntry::Tool(t)) => t,
            other => panic!("expected a tool entry, got {other:?}"),
        }
    }

    #[test]
    fn accumulates_deltas_then_flushes_on_assistant_message() {
        let mut s = ChatViewState::default();
        s.reduce(&AgentEvent::TextDelta("he".into()));
        s.reduce(&AgentEvent::TextDelta("llo".into()));
        assert_eq!(s.live_text, "hello");
        s.reduce(&AgentEvent::AssistantMessage(AssistantMessage {
            content: "hello".into(),
            tool_calls: vec![],
        }));
        assert_eq!(s.live_text, "");
        assert_eq!(
            s.entries,
            vec![ViewEntry::Message {
                role: Role::Assistant,
                content: "hello".into()
            }]
        );
    }

    #[test]
    fn hides_tool_only_turns_but_shows_mixed_ones() {
        let call = ToolCallRequest {
            id: "c".into(),
            name: "glob".into(),
            arguments: "{}".into(),
            thought_signature: None,
        };
        let mut s = ChatViewState::default();
        s.reduce(&AgentEvent::AssistantMessage(AssistantMessage {
            content: "  ".into(),
            tool_calls: vec![call.clone()],
        }));
        assert!(s.entries.is_empty());
        s.reduce(&AgentEvent::AssistantMessage(AssistantMessage {
            content: "looking".into(),
            tool_calls: vec![call],
        }));
        assert_eq!(s.entries.len(), 1);
    }

    #[test]
    fn tracks_a_tool_call_from_start_to_result_keeping_full_output() {
        let mut s = ChatViewState::default();
        s.reduce(&start("c1", "read_file", r#"{"path":"src/a.ts"}"#));
        assert_eq!(tool(&s).status, ToolStatus::Running);
        assert_eq!(tool(&s).detail, "src/a.ts");
        s.reduce(&result("c1", "line one\nline two"));
        assert_eq!(tool(&s).status, ToolStatus::Done);
        assert_eq!(tool(&s).detail, "src/a.ts · line one");
        assert_eq!(tool(&s).output.as_deref(), Some("line one\nline two"));
    }

    #[test]
    fn denied_calls_keep_their_detail_and_never_look_successful() {
        let mut s = ChatViewState::default();
        s.reduce(&start("c1", "run_bash", r#"{"command":"rm -rf x"}"#));
        s.reduce(&AgentEvent::ToolDenied {
            call_id: "c1".into(),
            tool_name: "run_bash".into(),
            reason: "the user declined".into(),
        });
        s.reduce(&result("c1", "Error: permission denied"));
        assert_eq!(tool(&s).status, ToolStatus::Denied);
        assert_eq!(tool(&s).detail, "rm -rf x · denied (the user declined)");
    }

    #[test]
    fn invalid_json_and_long_args_become_short_detail() {
        let mut s = ChatViewState::default();
        s.reduce(&start("c1", "x", "{oops"));
        assert_eq!(tool(&s).detail, "{oops");
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(100));
        s.reduce(&start("c2", "run_bash", &long));
        assert_eq!(tool(&s).detail.chars().count(), 58);
        assert!(tool(&s).detail.ends_with('…'));
        s.reduce(&start("c3", "x", r#"{"k":1}"#));
        assert_eq!(tool(&s).detail, r#"{"k":1}"#);
    }

    #[test]
    fn captures_errors_and_notices() {
        let mut s = ChatViewState::default();
        s.reduce(&AgentEvent::Error("boom".into()));
        s.notice("hi");
        assert_eq!(s.error.as_deref(), Some("boom"));
        assert_eq!(s.entries, vec![ViewEntry::Notice("hi".into())]);
    }
}
