//! High-confidence secret shapes: vendor-prefixed keys and explicit
//! `name = secret` assignments, so ordinary prose about configuration does
//! not trip it.

use std::sync::LazyLock;

use regex::Regex;

static SECRET_RULES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    [
        ("openai-key", r"\bsk-[A-Za-z0-9_-]{20,}\b"),
        ("anthropic-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}\b"),
        ("github-token", r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b"),
        ("github-fine-grained", r"\bgithub_pat_[A-Za-z0-9_]{20,}\b"),
        ("slack-token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}\b"),
        ("aws-access-key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
        ("google-api-key", r"\bAIza[A-Za-z0-9_-]{30,40}\b"),
        ("gitlab-token", r"\bglpat-[A-Za-z0-9_-]{20,}\b"),
        ("npm-token", r"\bnpm_[A-Za-z0-9]{30,}\b"),
        ("private-key-block", r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----"),
        ("jwt", r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{5,}\b"),
        ("credentials-in-url", r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@"),
        (
            "secret-assignment",
            r#"(?i)\b(?:api[_-]?key|apikey|access[_-]?token|auth[_-]?token|bearer|authorization|client[_-]?secret|secret[_-]?key|private[_-]?key|password|passwd|pwd|session[_-]?token|refresh[_-]?token|credential|credentials)\s*(?::|=|=>)\s*["']?([^\s"',;]{6,})"#,
        ),
    ]
    .into_iter()
    .map(|(name, pattern)| (name, Regex::new(pattern).unwrap()))
    .collect()
});

/// Names of the rules `text` trips, in rule order, each once.
pub fn detect_secrets(text: &str) -> Vec<&'static str> {
    SECRET_RULES
        .iter()
        .filter(|(_, rule)| rule.is_match(text))
        .map(|(name, _)| *name)
        .collect()
}

/// Replace every detected secret with `[REDACTED]`.
pub fn redact_secrets(text: &str) -> String {
    SECRET_RULES
        .iter()
        .fold(text.to_string(), |out, (_, rule)| {
            rule.replace_all(&out, "[REDACTED]").into_owned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_known_shapes_and_keeps_the_prose() {
        let cases = [
            (
                "key sk-abcdefghijklmnopqrstuvwx here",
                "key [REDACTED] here",
            ),
            (
                "token ghp_abcdefghijklmnopqrstuvwxyz0123",
                "token [REDACTED]",
            ),
            ("AKIAABCDEFGHIJKLMNOP", "[REDACTED]"),
            ("postgres://user:hunter22@db/x", "[REDACTED]db/x"),
            ("password = hunter2222", "[REDACTED]"),
            ("-----BEGIN RSA PRIVATE KEY-----", "[REDACTED]"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secrets(input), expected, "{input}");
        }
    }

    #[test]
    fn leaves_ordinary_text_alone_and_is_idempotent() {
        let prose = "set the password in your config, see sk- docs";
        assert_eq!(redact_secrets(prose), prose);
        let once = redact_secrets("api_key: abcdef123456");
        assert_eq!(redact_secrets(&once), once);
        assert!(detect_secrets(prose).is_empty());
        assert_eq!(
            detect_secrets("AKIAABCDEFGHIJKLMNOP and password=hunter2222"),
            vec!["aws-access-key", "secret-assignment"]
        );
    }
}
