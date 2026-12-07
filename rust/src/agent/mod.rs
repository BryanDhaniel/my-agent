//! Normalized conversation types shared by every provider and the runtime.

pub mod registry;
pub mod tools;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments, exactly as requested by the model.
    pub arguments: String,
    /// Opaque, provider-issued signature for this call. Gemini 3 rejects a
    /// functionCall part that is echoed back without it (400 INVALID_ARGUMENT).
    /// Providers that do not use it leave it `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRequest>,
}

/// Serialized with a `role` tag and camelCase fields, the same shape the
/// TypeScript version writes to its session logs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ChatMessage {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant(AssistantMessage),
    Tool {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        content: String,
    },
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
        }
    }
    /// The text of any message; for an assistant message, its prose.
    pub fn content(&self) -> &str {
        match self {
            Self::System { content } | Self::User { content } | Self::Tool { content, .. } => {
                content
            }
            Self::Assistant(message) => &message.content,
        }
    }
}

/// Cut `text` to at most `limit` characters (never splitting a UTF-8 char).
/// Returns `None` when it already fits.
pub fn truncate_chars(text: &str, limit: usize) -> Option<&str> {
    text.char_indices().nth(limit).map(|(at, _)| &text[..at])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_respects_char_boundaries() {
        assert_eq!(truncate_chars("héllo", 10), None);
        assert_eq!(truncate_chars("héllo", 2), Some("hé"));
        assert_eq!(truncate_chars("abc", 3), None);
    }

    #[test]
    fn chat_message_serializes_like_the_typescript_session_log() {
        let tool = ChatMessage::Tool {
            tool_call_id: "c1".into(),
            content: "ok".into(),
        };
        assert_eq!(
            serde_json::to_string(&tool).unwrap(),
            r#"{"role":"tool","toolCallId":"c1","content":"ok"}"#
        );
        let asst = ChatMessage::Assistant(AssistantMessage {
            content: "hi".into(),
            tool_calls: vec![ToolCallRequest {
                id: "c1".into(),
                name: "glob".into(),
                arguments: "{}".into(),
                thought_signature: None,
            }],
        });
        let json = serde_json::to_string(&asst).unwrap();
        assert_eq!(
            json,
            r#"{"role":"assistant","content":"hi","toolCalls":[{"id":"c1","name":"glob","arguments":"{}"}]}"#
        );
        assert_eq!(serde_json::from_str::<ChatMessage>(&json).unwrap(), asst);
    }
}
