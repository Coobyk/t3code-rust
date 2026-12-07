//! Bounded, redacted provider failures.
//!
//! This mirrors the shared provider failure rules; it lives here until the
//! provider-core crate exposes them.

use std::sync::OnceLock;

use regex::{Captures, Regex};
use t3rs_contracts::{OrchestrationV2ProviderFailure, OrchestrationV2ProviderFailureClass};

use crate::tools::truncate_utf16;

pub const MAX_PROVIDER_FAILURE_MESSAGE_LENGTH: usize = 4_096;
const MAX_PROVIDER_FAILURE_CODE_LENGTH: usize = 128;
const DEFAULT_PROVIDER_FAILURE_MESSAGE: &str = "Provider turn failed.";
const REQUEST_TOO_LARGE_MESSAGE: &str = "This thread's request is too large for the provider (HTTP 413), so retrying fails the same way. Start a fresh session with /clear, or continue in a new thread.";

struct Patterns {
    too_large_status: Regex,
    too_large_reason: Regex,
    url: Regex,
    auth_scheme: Regex,
    quoted_secret: Regex,
    bare_secret: Regex,
    api_key: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let names =
            "(?:access[_-]?token|api[_-]?key|authorization|credential|password|secret|token)";
        Patterns {
            too_large_status: Regex::new(
                r"(?i)^\s*(?:(?:API Error|Error|HTTP|status)(?:\s*:)?\s*)?413\b",
            )
            .unwrap(),
            too_large_reason: Regex::new(r"\b(?:Request Entity|Payload|Content) Too Large\b")
                .unwrap(),
            url: Regex::new(r#"(?i)\bhttps?://[^\s<>"']+"#).unwrap(),
            auth_scheme: Regex::new(r"(?i)\b(Bearer|Basic)\s+[^\s,;]+").unwrap(),
            quoted_secret: Regex::new(&format!(
                r#"(?i)(["'][\w-]*{names}["']\s*:\s*["'])[^"']*(["'])"#
            ))
            .unwrap(),
            bare_secret: Regex::new(&format!(
                r#"(?i)((?:^|[^\w-])[\w-]*{names}\b\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)"#
            ))
            .unwrap(),
            api_key: Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}\b").unwrap(),
        }
    })
}

/// Drops credentials, query and fragment from a URL; keeps trailing punctuation.
fn redact_url(matched: &str) -> String {
    let trimmed = matched.trim_end_matches([')', ',', '.', ';', '!', '?']);
    let trailing = &matched[trimmed.len()..];
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return "[REDACTED_URL]".to_owned();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, "/"),
    };
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.is_empty() {
        return "[REDACTED_URL]".to_owned();
    }
    format!(
        "{}://{}{path}{trailing}",
        scheme.to_lowercase(),
        host.to_lowercase()
    )
}

pub fn redact_failure_text(value: &str) -> String {
    let patterns = patterns();
    let cleaned: String = value
        .chars()
        .map(|ch| match ch as u32 {
            0..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f => ' ',
            _ => ch,
        })
        .collect();
    let text = patterns
        .url
        .replace_all(&cleaned, |caps: &Captures| redact_url(&caps[0]));
    let text = patterns.auth_scheme.replace_all(&text, "$1 [REDACTED]");
    let text = patterns
        .quoted_secret
        .replace_all(&text, "${1}[REDACTED]${2}");
    let text = patterns.bare_secret.replace_all(&text, "${1}[REDACTED]");
    let text = patterns.api_key.replace_all(&text, "[REDACTED]");
    text.trim().to_owned()
}

fn bounded_text(value: &str, max_length: usize) -> String {
    let redacted = redact_failure_text(value);
    if redacted.encode_utf16().count() <= max_length {
        return redacted;
    }
    format!(
        "{}…",
        truncate_utf16(&redacted, max_length.saturating_sub(1))
    )
}

#[derive(Debug, Clone, Default)]
pub struct FailureInput<'a> {
    pub message: Option<&'a str>,
    pub code: Option<&'a str>,
    pub class: Option<OrchestrationV2ProviderFailureClass>,
    pub retryable: Option<bool>,
    pub reset_at: Option<&'a str>,
}

pub fn make_provider_failure(input: FailureInput<'_>) -> OrchestrationV2ProviderFailure {
    let patterns = patterns();
    let too_large = input.message.is_some_and(|message| {
        patterns.too_large_status.is_match(message) || patterns.too_large_reason.is_match(message)
    });
    let raw = if too_large {
        REQUEST_TOO_LARGE_MESSAGE
    } else {
        input.message.unwrap_or(DEFAULT_PROVIDER_FAILURE_MESSAGE)
    };
    let message = bounded_text(raw, MAX_PROVIDER_FAILURE_MESSAGE_LENGTH);
    let code = input
        .code
        .map(|code| bounded_text(code, MAX_PROVIDER_FAILURE_CODE_LENGTH))
        .filter(|code| !code.is_empty());
    let class = input
        .class
        .unwrap_or(OrchestrationV2ProviderFailureClass::UnknownValue);
    let reset_at = (class == OrchestrationV2ProviderFailureClass::UsageLimit)
        .then_some(input.reset_at)
        .flatten()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| Some(crate::time::format_iso(value.with_timezone(&chrono::Utc))));
    OrchestrationV2ProviderFailure {
        class,
        message: if message.is_empty() {
            DEFAULT_PROVIDER_FAILURE_MESSAGE.to_owned()
        } else {
            message
        },
        code,
        retryable: if too_large {
            Some(false)
        } else {
            input.retryable
        },
        reset_at,
        verification_url: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_and_urls() {
        let text = redact_failure_text(
            "failed https://user:pw@Example.com/a/b?token=1#x, Authorization: Bearer abc.def api_key=xyz sk-abcdefghijklmnopqrstu",
        );
        assert!(text.contains("https://example.com/a/b,"), "{text}");
        assert!(!text.contains("pw@"));
        assert!(!text.contains("abc.def"));
        assert!(!text.contains("xyz"));
        assert!(!text.contains("sk-abc"));
        assert_eq!(
            redact_failure_text(r#"{"password": "hunter2"}"#),
            r#"{"password": "[REDACTED]"}"#
        );
    }

    #[test]
    fn request_too_large_is_never_retryable() {
        let failure = make_provider_failure(FailureInput {
            message: Some("API Error: 413 Request Entity Too Large"),
            retryable: Some(true),
            ..Default::default()
        });
        assert_eq!(failure.message, REQUEST_TOO_LARGE_MESSAGE);
        assert_eq!(failure.retryable, Some(false));
    }

    #[test]
    fn bounds_message_and_gates_reset_at() {
        let long = "y".repeat(5_000);
        let failure = make_provider_failure(FailureInput {
            message: Some(&long),
            code: Some(""),
            reset_at: Some("2026-01-01T00:00:00Z"),
            ..Default::default()
        });
        assert_eq!(
            failure.message.chars().count(),
            MAX_PROVIDER_FAILURE_MESSAGE_LENGTH
        );
        assert!(failure.message.ends_with('…'));
        assert_eq!(failure.code, None);
        assert_eq!(failure.reset_at, None);
        let limited = make_provider_failure(FailureInput {
            class: Some(OrchestrationV2ProviderFailureClass::UsageLimit),
            reset_at: Some("2026-01-01T00:00:00Z"),
            ..Default::default()
        });
        assert_eq!(
            limited.reset_at,
            Some(Some("2026-01-01T00:00:00.000Z".to_owned()))
        );
        assert_eq!(limited.message, DEFAULT_PROVIDER_FAILURE_MESSAGE);
    }
}
