//! A Provider normalizes one LLM vendor behind a streaming chat interface.
//! Each speaks its vendor's HTTP API directly (there are no official Rust SDKs).

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod registry;
mod sse;

use std::fmt;
use std::str::FromStr;

use futures::stream::BoxStream;

use crate::agent::registry::ToolSpec;
use crate::agent::{AssistantMessage, ChatMessage};
use crate::config::{AgentConfig, ProviderName};

/// Reasoning effort, aligned with OpenAI's `reasoning_effort` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [ReasoningEffort; 5] =
        [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| {
                format!("Unknown effort \"{s}\" — expected low | medium | high | xhigh | max")
            })
    }
}

/// Provider usage normalized into one shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct StreamOptions {
    /// Tools the model may call; empty means none.
    pub tools: Vec<ToolSpec>,
    /// Overrides the provider's own effort setting for this call.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Events emitted while one Turn is generated. The last event is always
/// `Done` (with the assembled message) or `Error`.
#[derive(Debug)]
pub enum StreamEvent {
    TextDelta(String),
    Done {
        message: AssistantMessage,
        usage: Option<TokenUsage>,
    },
    Error(anyhow::Error),
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    /// Set the effort for later streams. Providers whose model does not
    /// support it ignore it, and never send the parameter (it would be a 400).
    fn set_reasoning_effort(&mut self, _effort: ReasoningEffort) {}
    /// Dropping the returned stream cancels the request.
    fn stream(
        &self,
        messages: Vec<ChatMessage>,
        options: StreamOptions,
    ) -> BoxStream<'static, StreamEvent>;
}

/// The one place a Provider is constructed.
pub fn create_provider(config: &AgentConfig) -> Box<dyn Provider> {
    let (key, model) = (config.api_key.clone(), config.model.clone());
    match config.provider {
        ProviderName::OpenAI => Box::new(openai::OpenAiProvider::openai(key, model)),
        ProviderName::Glm => Box::new(openai::OpenAiProvider::glm(key, model)),
        ProviderName::Anthropic => Box::new(anthropic::AnthropicProvider::new(key, model)),
        ProviderName::Gemini => Box::new(gemini::GeminiProvider::new(key, model)),
    }
}

/// Turn a non-2xx response into an error that carries the vendor's message.
async fn check_status(
    provider: &str,
    response: reqwest::Response,
) -> anyhow::Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    anyhow::bail!("{provider} request failed ({status}): {}", body.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_provider_picks_the_configured_vendor() {
        for (provider, name) in [
            (ProviderName::OpenAI, "openai"),
            (ProviderName::Anthropic, "anthropic"),
            (ProviderName::Gemini, "gemini"),
            (ProviderName::Glm, "glm"),
        ] {
            let config = AgentConfig {
                provider,
                model: "m".into(),
                api_key: "k".into(),
            };
            let p = create_provider(&config);
            assert_eq!(p.name(), name);
            assert_eq!(p.model(), "m");
        }
    }

    #[test]
    fn effort_parses_and_rejects() {
        assert_eq!(
            "xhigh".parse::<ReasoningEffort>(),
            Ok(ReasoningEffort::Xhigh)
        );
        assert!("ultra".parse::<ReasoningEffort>().is_err());
    }
}
