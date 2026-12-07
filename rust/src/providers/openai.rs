//! OpenAI chat completions (streaming). GLM speaks the same wire format, so
//! it is this provider pointed at another endpoint and key.

use std::collections::BTreeMap;

use futures::stream::{BoxStream, StreamExt};
use serde_json::{Value, json};

use super::registry::model_supports_reasoning;
use super::{Provider, ReasoningEffort, StreamEvent, StreamOptions, TokenUsage, check_status, sse};
use crate::agent::{AssistantMessage, ChatMessage, ToolCallRequest};

const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const GLM_BASE_URL: &str = "https://open.bigmodel.cn/api/paas/v4";

pub struct OpenAiProvider {
    client: reqwest::Client,
    name: &'static str,
    api_key: String,
    model: String,
    base_url: String,
    reasoning_effort: Option<ReasoningEffort>,
}

impl OpenAiProvider {
    pub fn new(name: &'static str, api_key: String, model: String, base_url: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            name,
            api_key,
            model,
            base_url,
            reasoning_effort: None,
        }
    }

    pub fn openai(api_key: String, model: String) -> Self {
        let base = std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| OPENAI_BASE_URL.into());
        Self::new("openai", api_key, model, base)
    }

    /// Zhipu AI GLM. Override the endpoint with GLM_BASE_URL (e.g. a gateway).
    pub fn glm(api_key: String, model: String) -> Self {
        let base = std::env::var("GLM_BASE_URL").unwrap_or_else(|_| GLM_BASE_URL.into());
        Self::new("glm", api_key, model, base)
    }
}

pub fn to_openai_message(m: &ChatMessage) -> Value {
    match m {
        ChatMessage::System { content } => json!({"role": "system", "content": content}),
        ChatMessage::User { content } => json!({"role": "user", "content": content}),
        ChatMessage::Assistant(a) => {
            let mut msg = json!({"role": "assistant", "content": a.content});
            if !a.tool_calls.is_empty() {
                msg["tool_calls"] = a
                    .tool_calls
                    .iter()
                    .map(|tc| json!({"id": tc.id, "type": "function", "function": {"name": tc.name, "arguments": tc.arguments}}))
                    .collect();
            }
            msg
        }
        ChatMessage::Tool {
            tool_call_id,
            content,
        } => {
            json!({"role": "tool", "tool_call_id": tool_call_id, "content": content})
        }
    }
}

/// Accumulates streamed tool-call deltas keyed by their index.
#[derive(Default)]
pub struct ToolCallAccumulator {
    partials: BTreeMap<u64, (String, String, String)>,
}

impl ToolCallAccumulator {
    pub fn add(&mut self, deltas: &Value) {
        for delta in deltas.as_array().into_iter().flatten() {
            let index = delta["index"].as_u64().unwrap_or(0);
            let partial = self.partials.entry(index).or_default();
            if let Some(id) = delta["id"].as_str().filter(|s| !s.is_empty()) {
                partial.0 = id.to_string();
            }
            if let Some(name) = delta["function"]["name"].as_str() {
                partial.1.push_str(name);
            }
            if let Some(args) = delta["function"]["arguments"].as_str() {
                partial.2.push_str(args);
            }
        }
    }

    pub fn finish(self) -> Vec<ToolCallRequest> {
        self.partials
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

fn usage_of(u: &Value) -> TokenUsage {
    TokenUsage {
        input_tokens: u["prompt_tokens"].as_u64(),
        output_tokens: u["completion_tokens"].as_u64(),
        total_tokens: u["total_tokens"].as_u64(),
        cached_input_tokens: u["prompt_tokens_details"]["cached_tokens"].as_u64(),
    }
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        self.name
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn set_reasoning_effort(&mut self, effort: ReasoningEffort) {
        self.reasoning_effort = Some(effort);
    }

    fn stream(
        &self,
        messages: Vec<ChatMessage>,
        options: StreamOptions,
    ) -> BoxStream<'static, StreamEvent> {
        let mut body = json!({
            "model": self.model,
            "messages": messages.iter().map(to_openai_message).collect::<Vec<_>>(),
            "stream": true,
            // Usage arrives in the final chunk so evaluation can report real counts.
            "stream_options": {"include_usage": true},
        });
        if !options.tools.is_empty() {
            body["tools"] = options
                .tools
                .iter()
                .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
                .collect();
        }
        // reasoning_effort is a 400 on a plain chat model, so only reasoning
        // models in the registry get it.
        if let Some(effort) = options.reasoning_effort.or(self.reasoning_effort)
            && model_supports_reasoning(self.name, &self.model)
        {
            body["reasoning_effort"] = json!(effort.as_str());
        }
        let request = self
            .client
            .post(format!(
                "{}/chat/completions",
                self.base_url.trim_end_matches('/')
            ))
            .bearer_auth(&self.api_key)
            .json(&body);
        let name = self.name;

        async_stream::stream! {
            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e.into()); return; }
            };
            let response = match check_status(name, response).await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e); return; }
            };

            let mut content = String::new();
            let mut calls = ToolCallAccumulator::default();
            let mut usage = None;
            let mut events = sse::events(response);
            while let Some(event) = events.next().await {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => { yield StreamEvent::Error(e); return; }
                };
                if event.data == "[DONE]" {
                    break;
                }
                let Ok(chunk) = serde_json::from_str::<Value>(&event.data) else { continue };
                if let Some(msg) = chunk["error"]["message"].as_str() {
                    yield StreamEvent::Error(anyhow::anyhow!("{name}: {msg}"));
                    return;
                }
                let delta = &chunk["choices"][0]["delta"];
                if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                    content.push_str(text);
                    yield StreamEvent::TextDelta(text.to_string());
                }
                calls.add(&delta["tool_calls"]);
                if chunk["usage"].is_object() {
                    usage = Some(usage_of(&chunk["usage"]));
                }
            }
            let message = AssistantMessage { content, tool_calls: calls.finish() };
            yield StreamEvent::Done { message, usage };
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_messages_to_openai_shape() {
        let asst = ChatMessage::Assistant(AssistantMessage {
            content: String::new(),
            tool_calls: vec![ToolCallRequest {
                id: "c1".into(),
                name: "glob".into(),
                arguments: "{}".into(),
                thought_signature: None,
            }],
        });
        assert_eq!(
            to_openai_message(&asst),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "glob", "arguments": "{}"}}
            ]})
        );
        assert_eq!(
            to_openai_message(&ChatMessage::Tool {
                tool_call_id: "c1".into(),
                content: "x".into()
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "x"})
        );
    }

    #[test]
    fn accumulates_tool_call_deltas_by_index() {
        let mut acc = ToolCallAccumulator::default();
        acc.add(&json!([{"index": 1, "id": "b", "function": {"name": "grep", "arguments": ""}}]));
        acc.add(
            &json!([{"index": 0, "id": "a", "function": {"name": "glob", "arguments": "{\"pat"}}]),
        );
        acc.add(&json!([{"index": 0, "function": {"arguments": "tern\":\"*\"}"}}]));
        acc.add(&Value::Null);
        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            (calls[0].id.as_str(), calls[0].arguments.as_str()),
            ("a", r#"{"pattern":"*"}"#)
        );
        assert_eq!(calls[1].name, "grep");
    }

    #[test]
    fn reads_usage_including_cached_tokens() {
        let u = usage_of(
            &json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            "prompt_tokens_details": {"cached_tokens": 4}}),
        );
        assert_eq!(u.cached_input_tokens, Some(4));
        assert_eq!(u.total_tokens, Some(15));
    }
}
