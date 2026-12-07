//! Google Gemini via the REST `streamGenerateContent` endpoint.
//!
//! Gemini differs from OpenAI/Anthropic in ways that matter here: system text
//! lives in `systemInstruction`, roles are user/model, a Tool Result is a
//! `functionResponse` part that must carry the *name* of the call it answers,
//! and schemas use uppercase types from an OpenAPI 3.0 subset.

use std::collections::{BTreeMap, HashMap};

use futures::stream::{BoxStream, StreamExt};
use serde_json::{Map, Value, json};

use super::anthropic::parse_object;
use super::registry::model_supports_reasoning;
use super::{Provider, ReasoningEffort, StreamEvent, StreamOptions, TokenUsage, check_status, sse};
use crate::agent::registry::ToolSpec;
use crate::agent::{AssistantMessage, ChatMessage, ToolCallRequest};

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

pub struct GeminiProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    base_url: String,
    reasoning_effort: Option<ReasoningEffort>,
}

impl GeminiProvider {
    pub fn new(api_key: String, model: String) -> Self {
        let base_url = std::env::var("GEMINI_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        Self {
            client: reqwest::Client::new(),
            api_key,
            model,
            base_url,
            reasoning_effort: None,
        }
    }
}

/// Gemini offers LOW/MEDIUM/HIGH; the two highest levels clamp to HIGH.
fn thinking_level(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "LOW",
        ReasoningEffort::Medium => "MEDIUM",
        ReasoningEffort::High | ReasoningEffort::Xhigh | ReasoningEffort::Max => "HIGH",
    }
}

impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        "gemini"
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
        let (system, contents) = to_gemini_request(&messages);
        let mut body = json!({"contents": contents});
        if let Some(system) = system {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        if !options.tools.is_empty() {
            body["tools"] = json!([{"functionDeclarations": to_gemini_tools(&options.tools)}]);
        }
        // An unsupported thinkingConfig is rejected by the API.
        if let Some(effort) = options.reasoning_effort.or(self.reasoning_effort)
            && model_supports_reasoning("gemini", &self.model)
        {
            body["generationConfig"] =
                json!({"thinkingConfig": {"thinkingLevel": thinking_level(effort)}});
        }
        let request = self
            .client
            .post(format!(
                "{}/models/{}:streamGenerateContent?alt=sse",
                self.base_url.trim_end_matches('/'),
                self.model
            ))
            .header("x-goog-api-key", &self.api_key)
            .json(&body);

        async_stream::stream! {
            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e.into()); return; }
            };
            let response = match check_status("gemini", response).await {
                Ok(r) => r,
                Err(e) => { yield StreamEvent::Error(e); return; }
            };

            let mut content = String::new();
            let mut calls = GeminiCallAccumulator::default();
            let mut usage = None;
            let mut events = sse::events(response);
            while let Some(event) = events.next().await {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => { yield StreamEvent::Error(e); return; }
                };
                let Ok(chunk) = serde_json::from_str::<Value>(&event.data) else { continue };
                if let Some(msg) = chunk["error"]["message"].as_str() {
                    yield StreamEvent::Error(anyhow::anyhow!("gemini: {msg}"));
                    return;
                }
                let parts = chunk["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default();
                let text: String = parts.iter().filter_map(|p| p["text"].as_str()).collect();
                if !text.is_empty() {
                    content.push_str(&text);
                    yield StreamEvent::TextDelta(text);
                }
                calls.add_parts(&parts);
                let um = &chunk["usageMetadata"];
                if um.is_object() {
                    usage = Some(TokenUsage {
                        input_tokens: um["promptTokenCount"].as_u64(),
                        output_tokens: um["candidatesTokenCount"].as_u64(),
                        total_tokens: um["totalTokenCount"].as_u64(),
                        cached_input_tokens: None,
                    });
                }
            }
            let message = AssistantMessage { content, tool_calls: calls.finish() };
            yield StreamEvent::Done { message, usage };
        }
        .boxed()
    }
}

pub fn to_gemini_request(messages: &[ChatMessage]) -> (Option<String>, Vec<Value>) {
    let mut system: Option<String> = None;
    let mut contents: Vec<Value> = Vec::new();
    // toolCallId -> tool name, so tool results can name their call.
    let mut name_by_id: HashMap<&str, &str> = HashMap::new();

    fn push(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
        if parts.is_empty() {
            return;
        }
        // Gemini prefers alternating turns; fold adjacent same-role content.
        if let Some(last) = contents.last_mut()
            && last["role"] == role
        {
            last["parts"]
                .as_array_mut()
                .expect("parts is an array")
                .extend(parts);
            return;
        }
        contents.push(json!({"role": role, "parts": parts}));
    }

    for m in messages {
        match m {
            ChatMessage::System { content } => {
                system = Some(match system {
                    Some(s) => format!("{s}\n{content}"),
                    None => content.clone(),
                });
            }
            ChatMessage::User { content } => {
                push(&mut contents, "user", vec![json!({"text": content})])
            }
            ChatMessage::Assistant(a) => {
                let mut parts = Vec::new();
                if !a.content.is_empty() {
                    parts.push(json!({"text": a.content}));
                }
                for tc in &a.tool_calls {
                    name_by_id.insert(&tc.id, &tc.name);
                    let mut part = json!({"functionCall": {"name": tc.name, "args": parse_object(&tc.arguments)}});
                    // Echo the signature on the SAME part as the call, or Gemini 3 returns 400.
                    if let Some(sig) = &tc.thought_signature {
                        part["thoughtSignature"] = json!(sig);
                    }
                    parts.push(part);
                }
                push(&mut contents, "model", parts);
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                let name = name_by_id
                    .get(tool_call_id.as_str())
                    .copied()
                    .unwrap_or(tool_call_id);
                push(
                    &mut contents,
                    "user",
                    vec![
                        json!({"functionResponse": {"name": name, "response": {"output": content}}}),
                    ],
                );
            }
        }
    }
    (system, contents)
}

const UNSUPPORTED_KEYWORDS: [&str; 7] = [
    "$schema",
    "additionalProperties",
    "$ref",
    "$defs",
    "$anchor",
    "$id",
    "examples",
];

/// Convert JSON Schema into Gemini's OpenAPI subset: uppercase `type`, drop
/// keywords it rejects, and fold numeric exclusive bounds (a 400 otherwise)
/// into inclusive ones so the constraint survives.
pub fn to_gemini_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in schema {
        let key = key.as_str();
        if UNSUPPORTED_KEYWORDS.contains(&key) {
            continue;
        }
        match (key, value) {
            ("type", Value::String(t)) => {
                out.insert("type".into(), json!(t.to_uppercase()));
            }
            ("exclusiveMinimum" | "exclusiveMaximum", _) => {
                let inclusive = if key == "exclusiveMinimum" {
                    "minimum"
                } else {
                    "maximum"
                };
                // An explicit inclusive bound wins over the folded one.
                if value.is_number() && !schema.contains_key(inclusive) {
                    out.insert(inclusive.into(), value.clone());
                }
            }
            ("properties", Value::Object(props)) => {
                let mapped = props
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.as_object()
                                .map_or_else(|| v.clone(), |o| Value::Object(to_gemini_schema(o))),
                        )
                    })
                    .collect();
                out.insert("properties".into(), Value::Object(mapped));
            }
            ("items", Value::Object(items)) => {
                out.insert("items".into(), Value::Object(to_gemini_schema(items)));
            }
            _ => {
                out.insert(key.into(), value.clone());
            }
        }
    }
    out
}

pub fn to_gemini_tools(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let params = t
                .parameters
                .as_object()
                .map(to_gemini_schema)
                .unwrap_or_default();
            json!({"name": t.name, "description": t.description, "parameters": params})
        })
        .collect()
}

#[derive(Debug, Default)]
struct Call {
    id: String,
    name: String,
    args: String,
    thought_signature: Option<String>,
}

/// Assembles streamed function calls. Gemini re-sends the accumulated call at
/// each index, so later chunks overwrite earlier ones at that index.
#[derive(Default)]
pub struct GeminiCallAccumulator {
    calls: BTreeMap<usize, Call>,
}

impl GeminiCallAccumulator {
    /// Record function-call parts with their `thoughtSignature`. Parts are
    /// indexed by the call's ordinal among them, so interleaved text parts do
    /// not shift the index.
    pub fn add_parts(&mut self, parts: &[Value]) {
        let calls = parts.iter().filter(|p| p["functionCall"].is_object());
        for (ordinal, part) in calls.enumerate() {
            let call = &part["functionCall"];
            let prev = self.calls.entry(ordinal).or_default();
            if let Some(id) = call["id"].as_str() {
                prev.id = id.into();
            }
            if let Some(name) = call["name"].as_str() {
                prev.name = name.into();
            }
            if !call["args"].is_null() {
                prev.args = call["args"].to_string();
            } else if prev.args.is_empty() {
                prev.args = "{}".into();
            }
            // A later chunk that omits the signature keeps the one already seen.
            if let Some(sig) = part["thoughtSignature"].as_str() {
                prev.thought_signature = Some(sig.into());
            }
        }
    }

    /// Complete Tool Calls in call order.
    pub fn finish(self) -> Vec<ToolCallRequest> {
        self.calls
            .into_iter()
            .map(|(index, c)| ToolCallRequest {
                id: if c.id.is_empty() {
                    format!(
                        "{}-{index}",
                        if c.name.is_empty() { "call" } else { &c.name }
                    )
                } else {
                    c.id
                },
                name: c.name,
                arguments: c.args,
                thought_signature: c.thought_signature,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str, args: &str, sig: Option<&str>) -> ToolCallRequest {
        ToolCallRequest {
            id: id.into(),
            name: name.into(),
            arguments: args.into(),
            thought_signature: sig.map(Into::into),
        }
    }

    fn assistant(content: &str, calls: Vec<ToolCallRequest>) -> ChatMessage {
        ChatMessage::Assistant(AssistantMessage {
            content: content.into(),
            tool_calls: calls,
        })
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn moves_and_joins_system_text_into_system_instruction() {
        let (system, contents) = to_gemini_request(&[
            ChatMessage::system("a"),
            ChatMessage::system("b"),
            ChatMessage::user("hi"),
        ]);
        assert_eq!(system.as_deref(), Some("a\nb"));
        assert_eq!(
            contents,
            vec![json!({"role": "user", "parts": [{"text": "hi"}]})]
        );
    }

    #[test]
    fn maps_assistant_turns_to_model_role_and_names_tool_results() {
        let (_, contents) = to_gemini_request(&[
            ChatMessage::user("go"),
            assistant(
                "looking",
                vec![call("c1", "glob", r#"{"pattern":"*"}"#, None)],
            ),
            ChatMessage::Tool {
                tool_call_id: "c1".into(),
                content: "a.ts".into(),
            },
        ]);
        assert_eq!(
            contents[1],
            json!({"role": "model", "parts": [
                {"text": "looking"},
                {"functionCall": {"name": "glob", "args": {"pattern": "*"}}},
            ]})
        );
        assert_eq!(
            contents[2],
            json!({"role": "user", "parts": [
                {"functionResponse": {"name": "glob", "response": {"output": "a.ts"}}}
            ]})
        );
    }

    #[test]
    fn echoes_thought_signature_on_the_same_part() {
        let (_, contents) =
            to_gemini_request(&[assistant("", vec![call("c1", "glob", "{}", Some("SIG"))])]);
        assert_eq!(contents[0]["parts"][0]["thoughtSignature"], "SIG");
        assert!(contents[0]["parts"][0]["functionCall"].is_object());
    }

    #[test]
    fn parses_invalid_arguments_as_empty_object() {
        let (_, contents) =
            to_gemini_request(&[assistant("", vec![call("c1", "glob", "{oops", None)])]);
        assert_eq!(contents[0]["parts"][0]["functionCall"]["args"], json!({}));
    }

    #[test]
    fn folds_adjacent_same_role_turns() {
        let (_, contents) = to_gemini_request(&[
            assistant(
                "",
                vec![call("a", "glob", "{}", None), call("b", "grep", "{}", None)],
            ),
            ChatMessage::Tool {
                tool_call_id: "a".into(),
                content: "1".into(),
            },
            ChatMessage::Tool {
                tool_call_id: "b".into(),
                content: "2".into(),
            },
            ChatMessage::user("next"),
        ]);
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 3);
        assert_eq!(contents[1]["parts"][1]["functionResponse"]["name"], "grep");
    }

    #[test]
    fn schema_uppercases_types_and_recurses() {
        let out = to_gemini_schema(&obj(json!({
            "type": "object",
            "properties": {"tags": {"type": "array", "items": {"type": "string"}}},
        })));
        assert_eq!(
            Value::Object(out),
            json!({"type": "OBJECT", "properties": {"tags": {"type": "ARRAY", "items": {"type": "STRING"}}}})
        );
    }

    #[test]
    fn schema_drops_unsupported_keywords() {
        let out = to_gemini_schema(&obj(json!({
            "$schema": "x", "additionalProperties": false, "$ref": "#/a", "$defs": {}, "$anchor": "a",
            "$id": "i", "examples": [1], "type": "string", "description": "kept",
        })));
        assert_eq!(
            Value::Object(out),
            json!({"type": "STRING", "description": "kept"})
        );
    }

    #[test]
    fn schema_folds_exclusive_bounds_into_inclusive_ones() {
        let out = to_gemini_schema(&obj(
            json!({"type": "integer", "exclusiveMinimum": 0, "maximum": 120000}),
        ));
        assert_eq!(
            Value::Object(out),
            json!({"type": "INTEGER", "minimum": 0, "maximum": 120000})
        );
        let both = to_gemini_schema(&obj(json!({"exclusiveMaximum": 9, "maximum": 5})));
        assert_eq!(Value::Object(both), json!({"maximum": 5}));
    }

    #[test]
    fn converts_tool_spec_to_function_declaration() {
        let spec = ToolSpec {
            name: "glob".into(),
            description: "find".into(),
            parameters: json!({"type": "object", "properties": {"p": {"type": "string"}}, "required": ["p"]}),
        };
        assert_eq!(
            to_gemini_tools(&[spec]),
            vec![json!({"name": "glob", "description": "find", "parameters":
                {"type": "OBJECT", "properties": {"p": {"type": "STRING"}}, "required": ["p"]}})]
        );
    }

    #[test]
    fn accumulator_orders_calls_and_lets_later_chunks_overwrite() {
        assert!(GeminiCallAccumulator::default().finish().is_empty());
        let mut acc = GeminiCallAccumulator::default();
        acc.add_parts(&[
            json!({"text": "hi"}),
            json!({"functionCall": {"name": "glob", "args": {"p": 1}}}),
        ]);
        acc.add_parts(&[
            json!({"functionCall": {"name": "glob", "args": {"p": 2}}}),
            json!({"functionCall": {"id": "given", "name": "grep"}}),
        ]);
        assert_eq!(
            acc.finish(),
            vec![
                call("glob-0", "glob", r#"{"p":2}"#, None),
                call("given", "grep", "{}", None)
            ]
        );
    }

    #[test]
    fn signature_survives_chunks_and_round_trips_into_the_next_request() {
        let mut acc = GeminiCallAccumulator::default();
        acc.add_parts(&[
            json!({"functionCall": {"name": "glob", "args": {}}, "thoughtSignature": "SIG"}),
        ]);
        acc.add_parts(&[json!({"functionCall": {"name": "glob", "args": {"p": 1}}})]);
        let calls = acc.finish();
        assert_eq!(calls[0].thought_signature.as_deref(), Some("SIG"));

        let (_, contents) = to_gemini_request(&[assistant("", calls)]);
        assert_eq!(contents[0]["parts"][0]["thoughtSignature"], "SIG");
    }
}
