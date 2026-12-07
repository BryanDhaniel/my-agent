//! The models a provider actually serves, from its own list endpoint, so the
//! model picker is not limited to the built-in registry. Base URLs honour the
//! same `*_BASE_URL` overrides as the chat clients.

use std::time::Duration;

use anyhow::{Context as _, bail};
use serde_json::Value;

use crate::config::ProviderName;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Never follow a misbehaving paginator forever.
const MAX_PAGES: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteModel {
    pub id: String,
    pub name: String,
}

fn base(env: &str, default: &str) -> String {
    std::env::var(env)
        .unwrap_or_else(|_| default.into())
        .trim_end_matches('/')
        .to_string()
}

/// `url?<size>=1000[&<cursor_key>=<cursor>]`, encoded.
fn with_query(
    url: &str,
    size: &str,
    cursor_key: &str,
    cursor: Option<&str>,
) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(url).context("invalid base URL")?;
    url.query_pairs_mut().append_pair(size, "1000");
    if let Some(cursor) = cursor {
        url.query_pairs_mut().append_pair(cursor_key, cursor);
    }
    Ok(url)
}

/// Every chat-capable model the key can use, sorted by id.
pub async fn list_models(
    provider: ProviderName,
    api_key: &str,
) -> anyhow::Result<Vec<RemoteModel>> {
    let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let request = match provider {
            ProviderName::OpenAI => client
                .get(format!(
                    "{}/models",
                    base("OPENAI_BASE_URL", super::openai::OPENAI_BASE_URL)
                ))
                .bearer_auth(api_key),
            ProviderName::Glm => client
                .get(format!(
                    "{}/models",
                    base("GLM_BASE_URL", super::openai::GLM_BASE_URL)
                ))
                .bearer_auth(api_key),
            ProviderName::Anthropic => {
                let url = with_query(
                    &format!(
                        "{}/v1/models",
                        base("ANTHROPIC_BASE_URL", super::anthropic::DEFAULT_BASE_URL)
                    ),
                    "limit",
                    "after_id",
                    cursor.as_deref(),
                )?;
                client
                    .get(url)
                    .header("x-api-key", api_key)
                    .header("anthropic-version", super::anthropic::API_VERSION)
            }
            ProviderName::Gemini => {
                let url = with_query(
                    &format!(
                        "{}/models",
                        base("GEMINI_BASE_URL", super::gemini::DEFAULT_BASE_URL)
                    ),
                    "pageSize",
                    "pageToken",
                    cursor.as_deref(),
                )?;
                client.get(url).header("x-goog-api-key", api_key)
            }
        };
        let response = request.send().await.context("request failed")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        if !status.is_success() {
            let message = body["error"]["message"]
                .as_str()
                .or(body["error"].as_str())
                .unwrap_or("no details");
            bail!("HTTP {}: {message}", status.as_u16());
        }
        let (page, next) = parse(provider, &body);
        models.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

/// One page of a list response and the cursor for the next, if any.
pub fn parse(provider: ProviderName, body: &Value) -> (Vec<RemoteModel>, Option<String>) {
    let text = |v: &Value| v.as_str().map(str::to_string);
    match provider {
        ProviderName::OpenAI | ProviderName::Glm => {
            let models = body["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| text(&m["id"]))
                .filter(|id| provider == ProviderName::Glm || is_chat_model(id))
                .map(|id| RemoteModel {
                    name: id.clone(),
                    id,
                })
                .collect();
            (models, None)
        }
        ProviderName::Anthropic => {
            let models = body["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    let id = text(&m["id"])?;
                    Some(RemoteModel {
                        name: text(&m["display_name"]).unwrap_or_else(|| id.clone()),
                        id,
                    })
                })
                .collect();
            let next = (body["has_more"] == true)
                .then(|| text(&body["last_id"]))
                .flatten();
            (models, next)
        }
        ProviderName::Gemini => {
            let models = body["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| {
                    m["supportedGenerationMethods"]
                        .as_array()
                        .is_some_and(|methods| methods.iter().any(|x| x == "generateContent"))
                })
                .filter_map(|m| {
                    let id = text(&m["name"])?;
                    let id = id.strip_prefix("models/").unwrap_or(&id).to_string();
                    Some(RemoteModel {
                        name: text(&m["displayName"]).unwrap_or_else(|| id.clone()),
                        id,
                    })
                })
                .collect();
            (
                models,
                text(&body["nextPageToken"]).filter(|t| !t.is_empty()),
            )
        }
    }
}

/// OpenAI's list includes embedding, speech, image and moderation models,
/// which the chat endpoint rejects.
fn is_chat_model(id: &str) -> bool {
    const NOT_CHAT: [&str; 11] = [
        "embedding",
        "tts",
        "whisper",
        "dall-e",
        "moderation",
        "transcribe",
        "image",
        "realtime",
        "audio",
        "davinci",
        "babbage",
    ];
    !NOT_CHAT.iter().any(|word| id.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ids(models: &[RemoteModel]) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn page_cursors_are_encoded() {
        let url = with_query("https://x.dev/v1/models", "limit", "after_id", Some("a+b=")).unwrap();
        assert_eq!(
            url.as_str(),
            "https://x.dev/v1/models?limit=1000&after_id=a%2Bb%3D"
        );
    }

    #[test]
    fn openai_keeps_chat_models_only() {
        let body = json!({"data": [
            {"id": "gpt-4o-mini"}, {"id": "text-embedding-3-small"}, {"id": "tts-1"},
            {"id": "whisper-1"}, {"id": "o3"}, {"id": "gpt-4o-realtime-preview"}, {"id": "dall-e-3"},
        ]});
        let (models, next) = parse(ProviderName::OpenAI, &body);
        assert_eq!(ids(&models), vec!["gpt-4o-mini", "o3"]);
        assert_eq!(next, None);
        let (glm, _) = parse(
            ProviderName::Glm,
            &json!({"data": [{"id": "glm-4.6"}, {"id": "embedding-3"}]}),
        );
        assert_eq!(
            ids(&glm),
            vec!["glm-4.6", "embedding-3"],
            "GLM ids are not OpenAI's"
        );
    }

    #[test]
    fn anthropic_pages_by_last_id() {
        let body = json!({"data": [{"id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5"}], "has_more": true, "last_id": "claude-sonnet-4-5"});
        let (models, next) = parse(ProviderName::Anthropic, &body);
        assert_eq!(
            models,
            vec![RemoteModel {
                id: "claude-sonnet-4-5".into(),
                name: "Claude Sonnet 4.5".into()
            }]
        );
        assert_eq!(next.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            parse(
                ProviderName::Anthropic,
                &json!({"data": [], "has_more": false})
            )
            .1,
            None
        );
    }

    #[test]
    fn gemini_keeps_generate_content_models_and_strips_the_prefix() {
        let body = json!({"models": [
            {"name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash", "supportedGenerationMethods": ["generateContent", "countTokens"]},
            {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]},
        ], "nextPageToken": "p2"});
        let (models, next) = parse(ProviderName::Gemini, &body);
        assert_eq!(
            models,
            vec![RemoteModel {
                id: "gemini-2.5-flash".into(),
                name: "Gemini 2.5 Flash".into()
            }]
        );
        assert_eq!(next.as_deref(), Some("p2"));
    }
}
