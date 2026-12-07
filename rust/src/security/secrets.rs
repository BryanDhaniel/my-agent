//! High-confidence secret shapes: vendor-prefixed keys and explicit
//! `name = secret` assignments, so ordinary prose about configuration does
//! not trip it.

use std::sync::LazyLock;

use regex::Regex;

static SECRET_RULES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\bsk-[A-Za-z0-9_-]{20,}\b",
        r"\bsk-ant-[A-Za-z0-9_-]{20,}\b",
        r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b",
        r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
        r"\bxox[abprs]-[A-Za-z0-9-]{10,}\b",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        r"\bAIza[A-Za-z0-9_-]{30,40}\b",
        r"\bglpat-[A-Za-z0-9_-]{20,}\b",
        r"\bnpm_[A-Za-z0-9]{30,}\b",
        r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----",
        r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{5,}\b",
        r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@",
        r#"(?i)\b(?:api[_-]?key|apikey|access[_-]?token|auth[_-]?token|bearer|authorization|client[_-]?secret|secret[_-]?key|private[_-]?key|password|passwd|pwd|session[_-]?token|refresh[_-]?token|credential|credentials)\s*(?::|=|=>)\s*["']?([^\s"',;]{6,})"#,
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

/// Replace every detected secret with `[REDACTED]`.
pub fn redact_secrets(text: &str) -> String {
    SECRET_RULES.iter().fold(text.to_string(), |out, rule| {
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
    }
}
