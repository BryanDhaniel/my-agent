//! Command-line flags, `.env` loading and provider/model/key resolution.

use crate::credentials::{Credentials, SelectionStore};
use crate::security::SecurityMode;
use std::path::Path;

use crate::providers::registry::{PROVIDERS, ProviderDefinition};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderName {
    OpenAI,
    Anthropic,
    Gemini,
    Glm,
}

impl ProviderName {
    pub const ALL: [ProviderName; 4] = [Self::OpenAI, Self::Anthropic, Self::Gemini, Self::Glm];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Glm => "glm",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == value)
    }

    /// Env var the provider's key is read from. Keys never live in source.
    pub fn api_key_env(self) -> &'static str {
        match self {
            Self::OpenAI => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::Glm => "GLM_API_KEY",
        }
    }

    /// This provider's registry entry (display name, models, default).
    pub fn definition(self) -> &'static ProviderDefinition {
        PROVIDERS
            .iter()
            .find(|p| p.id == self)
            .expect("every provider has a registry entry")
    }

    pub fn default_model(self) -> &'static str {
        self.definition().default_model
    }

    /// True when the provider's API key is set (environment or .env files).
    /// A key is available, from the credential store or the environment.
    pub fn configured(self) -> bool {
        Credentials::default().resolve(self).is_some()
    }
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub provider: ProviderName,
    pub model: String,
    pub api_key: String,
    pub security_mode: SecurityMode,
}

#[derive(Debug, Default, PartialEq)]
pub struct CliFlags {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub continue_last: bool,
    pub yolo: bool,
    pub debug: bool,
    pub security_mode: Option<String>,
    pub help: bool,
}

pub const USAGE: &str = "my-agent — a hand-rolled terminal coding agent

Usage: my-agent [flags]
       my-agent eval [options]   run the evaluation tasks (see my-agent eval --help)

Flags:
  --provider <name>   LLM provider: openai | anthropic | gemini | glm (default: openai)
  --model <id>        Model id override (default depends on provider)
  --continue          Resume the most recent session
  --session <id>      Resume a specific session by id
  --yolo              Skip permission prompts (security policy still applies)
  --debug              Verbose execution logs (run ids, timings, retries)
  --security-mode <m>  restricted | workspace | permissive (default: workspace)
  --help              Show this help
";

pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<CliFlags, String> {
    let mut flags = CliFlags::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match arg.as_str() {
            "--provider" => flags.provider = Some(value("--provider")?),
            "--model" => flags.model = Some(value("--model")?),
            "--session" => flags.session_id = Some(value("--session")?),
            "--security-mode" => flags.security_mode = Some(value("--security-mode")?),
            "--continue" => flags.continue_last = true,
            "--yolo" => flags.yolo = true,
            "--debug" => flags.debug = true,
            "--help" | "-h" => flags.help = true,
            other => return Err(format!("Unknown flag: {other}\n\n{USAGE}")),
        }
    }
    Ok(flags)
}

/// Parse one `.env` line into `(key, value)`, stripping one layer of quotes.
fn parse_dotenv_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let line = line.strip_prefix("export ").map_or(line, str::trim_start);
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    let valid_key = key
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_key {
        return None;
    }
    let value = value.trim();
    let unquoted = [('"', '"'), ('\'', '\'')]
        .iter()
        .find_map(|&(open, close)| value.strip_prefix(open)?.strip_suffix(close));
    Some((key, unquoted.unwrap_or(value)))
}

/// Load `.env.local` then `.env` from `dir` into the process environment.
/// Precedence: real environment > .env.local > .env — nothing is overwritten.
///
/// # Safety
/// Mutates the process environment: call before any other thread starts.
pub unsafe fn load_dotenv(dir: &Path) {
    for file in [".env.local", ".env"] {
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        for (key, value) in text.lines().filter_map(parse_dotenv_line) {
            if std::env::var_os(key).is_none() {
                // SAFETY: the caller guarantees no other thread is running.
                unsafe { std::env::set_var(key, value) };
            }
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// Provider: `--provider`, `MY_AGENT_PROVIDER`, the saved selection (if
/// it still has a key), the first configured provider, then openai. Model:
/// `--model`, `MY_AGENT_MODEL`, the saved model for that provider, then its
/// default. The key may be empty: the TUI still starts so /provider can add
/// one.
pub fn load_config(flags: &CliFlags) -> Result<AgentConfig, String> {
    let saved = SelectionStore::default().load();
    let provider = match flags
        .provider
        .clone()
        .or_else(|| env_non_empty("MY_AGENT_PROVIDER"))
    {
        Some(name) => ProviderName::parse(&name).ok_or_else(|| {
            let all: Vec<_> = ProviderName::ALL.iter().map(|p| p.as_str()).collect();
            format!("Unknown provider \"{name}\" — expected {}", all.join(" | "))
        })?,
        None => saved
            .as_ref()
            .map(|(p, _)| *p)
            .filter(|p| p.configured())
            .or_else(|| ProviderName::ALL.into_iter().find(|p| p.configured()))
            .unwrap_or(ProviderName::OpenAI),
    };

    let api_key = Credentials::default()
        .resolve(provider)
        .map(|(key, _)| key)
        .unwrap_or_default();

    let model = flags
        .model
        .clone()
        .or_else(|| env_non_empty("MY_AGENT_MODEL"))
        .or_else(|| saved.filter(|(p, _)| *p == provider).map(|(_, m)| m))
        .unwrap_or_else(|| provider.default_model().to_string());

    let security_mode = SecurityMode::resolve(flags.security_mode.as_deref())?;

    Ok(AgentConfig {
        provider,
        model,
        api_key,
        security_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_flags() {
        let flags = parse_args(args(&[
            "--provider",
            "gemini",
            "--model",
            "m",
            "--yolo",
            "--continue",
        ]))
        .unwrap();
        assert_eq!(flags.provider.as_deref(), Some("gemini"));
        assert_eq!(flags.model.as_deref(), Some("m"));
        assert!(flags.yolo && flags.continue_last && !flags.help);
        assert!(parse_args(args(&["-h"])).unwrap().help);
    }

    #[test]
    fn rejects_unknown_flags_and_missing_values() {
        assert!(
            parse_args(args(&["--nope"]))
                .unwrap_err()
                .starts_with("Unknown flag: --nope")
        );
        assert_eq!(
            parse_args(args(&["--model"])).unwrap_err(),
            "--model requires a value"
        );
    }

    #[test]
    fn parses_dotenv_lines() {
        assert_eq!(parse_dotenv_line("A=1"), Some(("A", "1")));
        assert_eq!(
            parse_dotenv_line("  export KEY = \"quoted value\"  "),
            Some(("KEY", "quoted value"))
        );
        assert_eq!(parse_dotenv_line("K='single'"), Some(("K", "single")));
        assert_eq!(parse_dotenv_line("# comment"), None);
        assert_eq!(parse_dotenv_line("1BAD=x"), None);
        assert_eq!(parse_dotenv_line("EMPTY="), Some(("EMPTY", "")));
    }

    #[test]
    fn every_provider_has_a_default_model() {
        for p in ProviderName::ALL {
            assert!(!p.default_model().is_empty());
        }
        assert_eq!(ProviderName::Anthropic.default_model(), "claude-sonnet-4-5");
    }

    #[test]
    fn unknown_provider_is_a_config_error() {
        let flags = CliFlags {
            provider: Some("nope".into()),
            ..Default::default()
        };
        assert_eq!(
            load_config(&flags).unwrap_err(),
            "Unknown provider \"nope\" — expected openai | anthropic | gemini | glm"
        );
    }
}
