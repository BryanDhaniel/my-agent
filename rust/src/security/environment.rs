//! Environment access. The agent's own environment is never handed to tools
//! wholesale: secret-shaped variables are withheld and values are redacted.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use super::secrets::redact_secrets;
use super::{Capability, EnvironmentPolicy};

static SECRET_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(_API_KEY|_TOKEN|_SECRET|_PASSWORD|_PASSWD|_PRIVATE_KEY|_CREDENTIALS?|_CONNECTION_STRING)$|^(AWS_|OPENAI_|ANTHROPIC_|GEMINI_|GLM_)|^(GITHUB_TOKEN|NPM_TOKEN|DATABASE_URL)$",
    )
    .unwrap()
});

pub fn is_secret_env_var(name: &str) -> bool {
    SECRET_ENV.is_match(name)
}

fn may_read(name: &str, policy: &EnvironmentPolicy, capabilities: &BTreeSet<Capability>) -> bool {
    if policy.denied_variables.iter().any(|v| v == name) || is_secret_env_var(name) {
        return false;
    }
    policy.allowed_variables.iter().any(|v| v == name)
        || (policy.allow_safe_variables && capabilities.contains(&Capability::EnvironmentReadSafe))
}

/// The filtered, redacted view of `source` that child processes receive.
pub fn safe_environment(
    source: impl IntoIterator<Item = (String, String)>,
    policy: &EnvironmentPolicy,
    capabilities: &BTreeSet<Capability>,
) -> Vec<(String, String)> {
    source
        .into_iter()
        .filter(|(name, _)| may_read(name, policy, capabilities))
        .map(|(name, value)| (name, redact_secrets(&value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn detects_secret_shaped_names() {
        for name in [
            "OPENAI_API_KEY",
            "MY_TOKEN",
            "DB_PASSWORD",
            "AWS_REGION",
            "GITHUB_TOKEN",
            "GEMINI_BASE_URL",
        ] {
            assert!(is_secret_env_var(name), "{name}");
        }
        for name in ["PATH", "HOME", "NODE_ENV", "TOKENIZER"] {
            assert!(!is_secret_env_var(name), "{name}");
        }
    }

    #[test]
    fn filters_and_redacts_what_tools_receive() {
        let caps: BTreeSet<_> = [Capability::EnvironmentReadSafe].into();
        let policy = EnvironmentPolicy {
            allow_safe_variables: true,
            denied_variables: vec!["HOME".into()],
            ..Default::default()
        };
        let out = safe_environment(
            env(&[
                ("PATH", "/bin"),
                ("HOME", "/h"),
                ("OPENAI_API_KEY", "sk-abc"),
                ("NOTE", "token sk-aaaaaaaaaaaaaaaaaaaaaaaa"),
            ]),
            &policy,
            &caps,
        );
        assert_eq!(out, env(&[("PATH", "/bin"), ("NOTE", "token [REDACTED]")]));
    }

    #[test]
    fn without_the_capability_only_allowlisted_names_pass() {
        let policy = EnvironmentPolicy {
            allow_safe_variables: true,
            allowed_variables: vec!["PATH".into()],
            ..Default::default()
        };
        let out = safe_environment(
            env(&[("PATH", "/bin"), ("LANG", "C")]),
            &policy,
            &BTreeSet::new(),
        );
        assert_eq!(out, env(&[("PATH", "/bin")]));
    }
}
