//! Anthropic Messages API (streaming).

use std::collections::BTreeMap;

use futures::stream::{BoxStream, StreamExt};
use serde_json::{Map, Value, json};

use super::{Provider, StreamEvent, StreamOptions, check_status, sse};
use crate::agent::registry::ToolSpec;
use crate::agent::{AssistantMessage, ChatMessage, ToolCallRequest};

const MAX_TOKENS: u32 = 8192;
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) const API_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
}

impl AnthropicProvider {
    pub fn new(api_key: String, model: String) -> Self {
        let base_url =
            std::env::var("ANTHROPIC_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        Self {
            client: reqwest::Client::new(),
            api_key,
            model,
            base_url,
        }
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }
    fn model(&self) -> &str {
        &self.model
    }

    fn stream(
        &self,
        messages: Vec<ChatMessage>,
        options: StreamOptions,
    ) -> BoxStream<'static, StreamEvent> {
        let (system, messages) = to_anthropic_params(&messages);
        let mut body = json!({
            "model": self.model,
            "max_tokens": MAX_TOKENS,
            "messages": messages,
            "stream": true,
        });
        if let Some(system) = system {
            body["system"] = json!(system);
        }
        if !options.tools.is_empty() {
            body["tools"] = json!(to_anthropic_tools(&options.tools));
        }
        let request = self
            .client
            .post(format!(
                "{}/v1/messages",
                self.base_url.trim_end_matches('/')
            ))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
            .json(&body);

        async_stream::stream! {
            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e.into()); return; }
            };
            let response = match check_status("anthropic", response).await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e); return; }
            };

            let mut content = String::new();
            let mut blocks = ContentBlockTracker::default();
            let mut events = sse::events(response);
            while let Some(event) = events.next().await {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => { yield StreamEvent::Error(e); return; }
                };
                let Ok(data) = serde_json::from_str::<Value>(&event.data) else { continue };
                let index = data["index"].as_u64().unwrap_or(0) as usize;
                match data["type"].as_str() {
                    Some("content_block_start") if data["content_block"]["type"] == "tool_use" => {
                        let block = &data["content_block"];
                        blocks.start(
                            index,
                            block["id"].as_str().unwrap_or_default(),
                            block["name"].as_str().unwrap_or_default(),
                        );
                    }
                    Some("content_block_delta") => {
                        let delta = &data["delta"];
                        match delta["type"].as_str() {
                            Some("text_delta") => {
                                let text = delta["text"].as_str().unwrap_or_default().to_string();
                                content.push_str(&text);
                                yield StreamEvent::TextDelta(text);
                            }
                            Some("input_json_delta") => {
                                blocks.append_json(index, delta["partial_json"].as_str().unwrap_or_default());
                            }
                            _ => {}
                        }
                    }
                    Some("error") => {
                        let msg = data["error"]["message"].as_str().unwrap_or("stream error");
                        yield StreamEvent::Error(anyhow::anyhow!("anthropic: {msg}"));
                        return;
                    }
                    _ => {}
                }
            }
            let message = AssistantMessage { content, tool_calls: blocks.finish() };
            yield StreamEvent::Done { message, usage: None };
        }
        .boxed()
    }
}

/// Translate normalized history into Anthropic's shape: system text moves to a
/// top-level param, Tool Results become `tool_result` blocks grouped into the
/// user message that must follow their Tool Calls.
pub fn to_anthropic_params(messages: &[ChatMessage]) -> (Option<String>, Vec<Value>) {
    let mut system: Option<String> = None;
    let mut out = Vec::new();
    let mut pending: Vec<Value> = Vec::new();

    let flush = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({"role": "user", "content": std::mem::take(pending)}));
        }
    };

    for m in messages {
        match m {
            ChatMessage::System { content } => {
                system = Some(match system {
                    Some(s) => format!("{s}\n{content}"),
                    None => content.clone(),
                });
            }
            ChatMessage::User { content } => {
                flush(&mut pending, &mut out);
                out.push(json!({"role": "user", "content": content}));
            }
            ChatMessage::Assistant(a) => {
                flush(&mut pending, &mut out);
                let mut content = Vec::new();
                if !a.content.is_empty() {
                    content.push(json!({"type": "text", "text": a.content}));
                }
                for tc in &a.tool_calls {
                    content.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": parse_object(&tc.arguments),
                    }));
                }
                out.push(json!({"role": "assistant", "content": content}));
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                pending.push(
                    json!({"type": "tool_result", "tool_use_id": tool_call_id, "content": content}),
                );
            }
        }
    }
    flush(&mut pending, &mut out);
    (system, out)
}

/// Parse tool-call arguments as a JSON object; anything else becomes `{}`.
pub fn parse_object(raw: &str) -> Value {
    let raw = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => Value::Object(Map::new()),
    }
}

pub fn to_anthropic_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(
            |t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}),
        )
        .collect()
}

/// Assembles scattered `input_json_delta` chunks into complete Tool Calls.
#[derive(Default)]
pub struct ContentBlockTracker {
    tools: BTreeMap<usize, (String, String, String)>,
}

impl ContentBlockTracker {
    pub fn start(&mut self, index: usize, id: &str, name: &str) {
        self.tools
            .insert(index, (id.into(), name.into(), String::new()));
    }

    pub fn append_json(&mut self, index: usize, partial: &str) {
        if let Some(block) = self.tools.get_mut(&index) {
            block.2.push_str(partial);
        }
    }

    /// Finished Tool Calls in block order.
    pub fn finish(self) -> Vec<ToolCallRequest> {
        self.tools
            .into_values()
            .map(|(id, name, arguments)| ToolCallRequest {
                id,
                name,
                arguments,
                thought_signature: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str, args: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: id.into(),
            name: name.into(),
            arguments: args.into(),
            thought_signature: None,
        }
    }

    #[test]
    fn moves_system_text_to_the_top_level_param() {
        let (system, messages) = to_anthropic_params(&[
            ChatMessage::system("a"),
            ChatMessage::system("b"),
            ChatMessage::user("hi"),
        ]);
        assert_eq!(system.as_deref(), Some("a\nb"));
        assert_eq!(messages, vec![json!({"role": "user", "content": "hi"})]);
    }

    #[test]
    fn groups_tool_results_into_one_user_message_after_their_calls() {
        let (_, messages) = to_anthropic_params(&[
            ChatMessage::user("go"),
            ChatMessage::Assistant(AssistantMessage {
                content: "working".into(),
                tool_calls: vec![
                    call("t1", "glob", r#"{"pattern":"*"}"#),
                    call("t2", "grep", "{}"),
                ],
            }),
            ChatMessage::Tool {
                tool_call_id: "t1".into(),
                content: "r1".into(),
            },
            ChatMessage::Tool {
                tool_call_id: "t2".into(),
                content: "r2".into(),
            },
            ChatMessage::user("next"),
        ]);
        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[1]["content"][0],
            json!({"type": "text", "text": "working"})
        );
        assert_eq!(messages[1]["content"][1]["input"], json!({"pattern": "*"}));
        assert_eq!(
            messages[2],
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "r1"},
                {"type": "tool_result", "tool_use_id": "t2", "content": "r2"},
            ]})
        );
        assert_eq!(messages[3], json!({"role": "user", "content": "next"}));
    }

    #[test]
    fn parses_tool_use_input_and_tolerates_invalid_json() {
        assert_eq!(parse_object("{bad"), json!({}));
        assert_eq!(parse_object("[1]"), json!({}));
        assert_eq!(parse_object(""), json!({}));
        assert_eq!(parse_object(r#"{"a":1}"#), json!({"a": 1}));
    }

    #[test]
    fn maps_specs_to_input_schema_tools() {
        let spec = ToolSpec {
            name: "t".into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        };
        assert_eq!(
            to_anthropic_tools(&[spec]),
            vec![json!({"name": "t", "description": "d", "input_schema": {"type": "object"}})]
        );
    }

    #[test]
    fn tracker_assembles_scattered_json_deltas_in_block_order() {
        let mut tracker = ContentBlockTracker::default();
        tracker.start(2, "b", "second");
        tracker.start(1, "a", "first");
        tracker.append_json(1, r#"{"x":"#);
        tracker.append_json(2, "{}");
        tracker.append_json(1, "1}");
        tracker.append_json(9, "ignored");
        assert_eq!(
            tracker.finish(),
            vec![call("a", "first", r#"{"x":1}"#), call("b", "second", "{}")]
        );
        assert!(ContentBlockTracker::default().finish().is_empty());
    }
}
