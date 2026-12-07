//! Provider and model metadata. No credentials live here, ever.

use crate::config::ProviderName;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelCapabilities {
    pub tools: bool,
    pub vision: bool,
    /// Accepts reasoning controls (OpenAI `reasoning_effort`, Gemini `thinkingConfig`).
    pub reasoning: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelDefinition {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderDefinition {
    pub id: ProviderName,
    pub name: &'static str,
    pub default_model: &'static str,
    pub models: &'static [ModelDefinition],
}

const fn model(
    id: &'static str,
    name: &'static str,
    context_window: u64,
    vision: bool,
    reasoning: bool,
) -> ModelDefinition {
    ModelDefinition {
        id,
        name,
        context_window,
        capabilities: ModelCapabilities {
            tools: true,
            vision,
            reasoning,
        },
    }
}

/// Model ids are pinned to what each provider serves; they go stale before
/// the code does, which is why `/model` prints this list.
pub const PROVIDERS: &[ProviderDefinition] = &[
    ProviderDefinition {
        id: ProviderName::OpenAI,
        name: "OpenAI",
        default_model: "gpt-4o-mini",
        models: &[
            model("gpt-4o", "GPT-4o", 128_000, true, false),
            model("gpt-4o-mini", "GPT-4o mini", 128_000, true, false),
            model("gpt-4.1", "GPT-4.1", 1_047_576, true, false),
            model("gpt-4.1-mini", "GPT-4.1 mini", 1_047_576, true, false),
            model("gpt-4.1-nano", "GPT-4.1 nano", 1_047_576, true, false),
        ],
    },
    ProviderDefinition {
        id: ProviderName::Anthropic,
        name: "Anthropic",
        default_model: "claude-sonnet-4-5",
        models: &[
            model(
                "claude-sonnet-4-5",
                "Claude Sonnet 4.5",
                200_000,
                true,
                false,
            ),
            model("claude-opus-4-1", "Claude Opus 4.1", 200_000, true, false),
            model(
                "claude-3-5-haiku",
                "Claude 3.5 Haiku",
                200_000,
                false,
                false,
            ),
        ],
    },
    ProviderDefinition {
        id: ProviderName::Gemini,
        name: "Gemini",
        default_model: "gemini-2.5-flash",
        models: &[
            model(
                "gemini-3.5-flash-lite",
                "Gemini 3.5 Flash Lite",
                1_048_576,
                true,
                true,
            ),
            model(
                "gemini-3.8-flash",
                "Gemini 3.8 Flash",
                1_048_576,
                true,
                true,
            ),
        ],
    },
    ProviderDefinition {
        id: ProviderName::Glm,
        name: "GLM",
        default_model: "glm-4.6",
        models: &[
            model("glm-4.6", "GLM-4.6", 200_000, false, false),
            model("glm-4.5", "GLM-4.5", 128_000, false, false),
            model("glm-4.5-air", "GLM-4.5 Air", 128_000, false, false),
        ],
    },
];

pub fn get_provider(id: &str) -> Option<&'static ProviderDefinition> {
    PROVIDERS.iter().find(|p| p.id.as_str() == id)
}

pub fn find_model(provider_id: &str, model_id: &str) -> Option<&'static ModelDefinition> {
    get_provider(provider_id)?
        .models
        .iter()
        .find(|m| m.id == model_id)
}

/// True when the model accepts reasoning controls; sending them to any other
/// model is a 400, so providers gate on this.
pub fn model_supports_reasoning(provider_id: &str, model_id: &str) -> bool {
    find_model(provider_id, model_id).is_some_and(|m| m.capabilities.reasoning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_flag_is_per_model() {
        assert!(model_supports_reasoning("gemini", "gemini-3.8-flash"));
        assert!(!model_supports_reasoning("openai", "gpt-4o"));
        assert!(!model_supports_reasoning("openai", "unknown-model"));
        assert!(!model_supports_reasoning("nope", "gpt-4o"));
    }
}
