//! Classifies Codex turn errors.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::managed_errors::classify_codex_managed_error;
use crate::schema::TurnError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    UsageLimit,
    ProviderError,
    TransportError,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UsageLimit => "usage_limit",
            Self::ProviderError => "provider_error",
            Self::TransportError => "transport_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexFailure {
    /// Text safe to show the user.
    pub message: String,
    pub code: Option<String>,
    pub class: FailureClass,
    /// What Codex itself reported, before managed-error rewriting.
    pub native_message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryProgress {
    pub attempt: u32,
    pub max_attempts: u32,
}

/// `codexErrorInfo` is a bare code string or an object keyed by the code.
pub fn codex_error_info_code(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(code) => Some(code.clone()),
        Value::Object(object) => object.keys().next().cloned(),
        _ => None,
    }
}

fn http_status(detail: Option<&Value>) -> Option<i64> {
    detail?.get("httpStatusCode")?.as_i64()
}

/// Retry exhaustion only says why it failed through the last attempt's HTTP status.
fn exhaustion_http_status(error_info: Option<&Value>) -> Option<i64> {
    http_status(error_info?.get("responseTooManyFailedAttempts"))
}

fn is_usage_limit(code: Option<&str>, error_info: Option<&Value>) -> bool {
    matches!(code, Some("usageLimitExceeded" | "rateLimitExceeded"))
        || exhaustion_http_status(error_info) == Some(429)
}

pub fn codex_terminal_failure_class(
    error_info: Option<&Value>,
    code: Option<&str>,
) -> FailureClass {
    if is_usage_limit(code, error_info) {
        return FailureClass::UsageLimit;
    }
    let transport = [
        "responseStreamDisconnected",
        "responseStreamConnectionFailed",
        "httpConnectionFailed",
    ]
    .iter()
    .find_map(|key| error_info?.get(key));
    if transport.is_some_and(|detail| http_status(Some(detail)).is_none()) {
        return FailureClass::TransportError;
    }
    FailureClass::ProviderError
}

/// A completion error this vague cannot replace a more specific notification.
pub fn codex_terminal_error_needs_evidence(error_info: Option<&Value>, code: Option<&str>) -> bool {
    code == Some("other")
        || (code == Some("responseTooManyFailedAttempts")
            && exhaustion_http_status(error_info).is_none())
}

static RETRY_PROGRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d+)\s*/\s*(\d+)\b").expect("valid regex"));

/// Reads "Reconnecting... 2/5" style progress from a retry message.
pub fn parse_codex_retry_progress(message: &str) -> Option<RetryProgress> {
    let captures = RETRY_PROGRESS.captures(message)?;
    let attempt: u32 = captures[1].parse().ok()?;
    let max_attempts: u32 = captures[2].parse().ok()?;
    (attempt >= 1 && max_attempts >= 1).then_some(RetryProgress {
        attempt,
        max_attempts,
    })
}

/// Builds the failure for a turn error. Codex wraps structured service
/// failures in generic turn errors; the inner code and curated message win.
pub fn codex_failure_from_error(error: &TurnError) -> CodexFailure {
    let error_info = error.codex_error_info.as_ref();
    let code = codex_error_info_code(error_info);
    let class = codex_terminal_failure_class(error_info, code.as_deref());
    let details = error
        .additional_details
        .as_deref()
        .map(str::trim)
        .filter(|details| !details.is_empty());
    let mut failure = CodexFailure {
        message: details.unwrap_or(&error.message).to_owned(),
        code,
        class,
        native_message: error.message.clone(),
    };
    let native = serde_json::json!({
        "message": error.message,
        "additionalDetails": error.additional_details,
    });
    if let Some(managed) = classify_codex_managed_error(&native) {
        failure.message = managed.message.to_owned();
        failure.code = Some(managed.code.to_owned());
        if managed.usage_limit {
            failure.class = FailureClass::UsageLimit;
        }
    }
    failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn error(value: Value) -> TurnError {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn classifies_error_info() {
        let limit = codex_failure_from_error(&error(
            json!({"message": "limit", "codexErrorInfo": "usageLimitExceeded"}),
        ));
        assert_eq!(limit.class, FailureClass::UsageLimit);
        assert_eq!(limit.code.as_deref(), Some("usageLimitExceeded"));

        let exhausted = json!({"responseTooManyFailedAttempts": {"httpStatusCode": 429}});
        assert_eq!(
            codex_terminal_failure_class(Some(&exhausted), Some("responseTooManyFailedAttempts")),
            FailureClass::UsageLimit
        );
        assert!(!codex_terminal_error_needs_evidence(
            Some(&exhausted),
            Some("responseTooManyFailedAttempts")
        ));

        let dropped = json!({"responseStreamDisconnected": {"httpStatusCode": null}});
        assert_eq!(
            codex_terminal_failure_class(Some(&dropped), Some("responseStreamDisconnected")),
            FailureClass::TransportError
        );
        let rejected = json!({"httpConnectionFailed": {"httpStatusCode": 502}});
        assert_eq!(
            codex_terminal_failure_class(Some(&rejected), Some("httpConnectionFailed")),
            FailureClass::ProviderError
        );
        assert!(codex_terminal_error_needs_evidence(None, Some("other")));
    }

    #[test]
    fn managed_errors_replace_message_and_class() {
        let failure = codex_failure_from_error(&error(json!({
            "message": "{\"error\":{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}",
            "additionalDetails": "  ",
            "codexErrorInfo": "other"
        })));
        assert_eq!(failure.class, FailureClass::UsageLimit);
        assert_eq!(
            failure.code.as_deref(),
            Some("subscription_sharing_usage_limit_exceeded")
        );
        assert!(failure.message.starts_with("Your ChatGPT usage limit"));

        let details = codex_failure_from_error(&error(
            json!({"message": "generic", "additionalDetails": " specific "}),
        ));
        assert_eq!(details.message, "specific");
        assert_eq!(details.native_message, "generic");
    }

    #[test]
    fn parses_retry_progress() {
        assert_eq!(
            parse_codex_retry_progress("Reconnecting... 2/5"),
            Some(RetryProgress {
                attempt: 2,
                max_attempts: 5
            })
        );
        assert_eq!(parse_codex_retry_progress("Reconnecting... 0/5"), None);
        assert_eq!(parse_codex_retry_progress("waiting for network"), None);
    }
}
