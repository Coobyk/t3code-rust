//! Provider failure classification and the failure/retry turn items.
//!
//! Only curated text reaches a client: messages T3 raised itself, or the
//! generic category of the wrapper that failed. Raw provider text is used only
//! when an adapter passes it explicitly, and is redacted and bounded.

use serde_json::{json, Value};
use t3rs_contracts::{
    DateTimeUtc, NodeId, OrchestrationV2ProviderFailure, OrchestrationV2ProviderFailureClass,
    OrchestrationV2ProviderRetry, OrchestrationV2TurnItem, ProviderDriverKind, ProviderThreadId,
    ProviderTurnId, RunId, ThreadId, TurnItemId,
};

use super::clock::normalize_iso;
use super::error::ProviderAdapterError;
use super::ids;
use super::redact::bounded_text;

pub const MAX_PROVIDER_FAILURE_MESSAGE_LENGTH: usize = 4_096;
const MAX_PROVIDER_FAILURE_CODE_LENGTH: usize = 128;
const DEFAULT_PROVIDER_FAILURE_MESSAGE: &str = "Provider turn failed.";
const REQUEST_TOO_LARGE_MESSAGE: &str = "This thread's request is too large for the provider (HTTP 413), so retrying fails the same way. Start a fresh session with /clear, or continue in a new thread.";

/// Longest a provider retry may run before the adapter fails the turn.
pub const PROVIDER_RETRY_BUDGET_MS: u64 = 10 * 60 * 1000;

/// What to do after a provider CLI exits on its own. Only recognises the
/// output; the output itself stays out of the message.
pub fn provider_process_exit_guidance(output: Option<&str>) -> &'static str {
    match output {
        Some(output) if output.contains("EPERM") || output.contains("Operation not permitted") => {
            "It was denied access to a file or folder (EPERM). On macOS, allow T3 Code under System Settings > Privacy & Security > Files and Folders, or move the project out of Desktop, Documents, or Downloads, then retry the turn."
        }
        _ => "Check the server logs for the provider's output, then retry the turn.",
    }
}

fn starts_with_ignore_case(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len()
        && value.is_char_boundary(prefix.len())
        && value[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Gateways answer an oversized body with a 413 page; resending the same history fails identically.
fn is_request_too_large(message: &str) -> bool {
    if [
        "Request Entity Too Large",
        "Payload Too Large",
        "Content Too Large",
    ]
    .iter()
    .any(|reason| message.contains(reason))
    {
        return true;
    }
    let mut rest = message.trim_start();
    for prefix in ["API Error", "Error", "HTTP", "status"] {
        if starts_with_ignore_case(rest, prefix) {
            let after = &rest[prefix.len()..];
            let after_ws = after.trim_start();
            let after_colon = after_ws.strip_prefix(':').unwrap_or(after_ws);
            let candidate = after_colon.trim_start();
            // The prefix must be followed by a separator, not glued to the status.
            if candidate.len() != after.len() || after.is_empty() {
                rest = candidate;
            }
            break;
        }
    }
    rest.strip_prefix("413").is_some_and(|tail| {
        tail.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    })
}

#[derive(Debug, Default, Clone)]
pub struct ProviderFailureInput<'a> {
    pub cause: Option<&'a ProviderAdapterError>,
    pub message: Option<String>,
    pub code: Option<String>,
    pub class: Option<OrchestrationV2ProviderFailureClass>,
    pub retryable: Option<bool>,
    pub reset_at: Option<String>,
    pub verification_url: Option<String>,
}

pub fn make_provider_failure(input: ProviderFailureInput<'_>) -> OrchestrationV2ProviderFailure {
    let curated = input.cause.map(ProviderAdapterError::curated_messages);
    let request_too_large = input.message.as_deref().is_some_and(is_request_too_large);
    let raw_message = if request_too_large {
        REQUEST_TOO_LARGE_MESSAGE.to_owned()
    } else {
        input
            .message
            .or_else(|| curated.as_ref().and_then(|c| c.known.clone()))
            .or_else(|| curated.as_ref().and_then(|c| c.category.clone()))
            .unwrap_or_else(|| DEFAULT_PROVIDER_FAILURE_MESSAGE.to_owned())
    };
    let message = bounded_text(&raw_message, MAX_PROVIDER_FAILURE_MESSAGE_LENGTH);
    let code = input
        .code
        .map(|code| bounded_text(&code, MAX_PROVIDER_FAILURE_CODE_LENGTH))
        .filter(|code| !code.is_empty());
    let class = input
        .class
        .unwrap_or(OrchestrationV2ProviderFailureClass::UnknownValue);
    let reset_at = match (&class, input.reset_at.as_deref()) {
        (OrchestrationV2ProviderFailureClass::UsageLimit, Some(reset_at)) => {
            normalize_iso(reset_at).map(Some)
        }
        _ => None,
    };
    let verification_url = input
        .verification_url
        .filter(|url| is_google_account_verification_url(url));
    OrchestrationV2ProviderFailure {
        class,
        message: if message.is_empty() {
            DEFAULT_PROVIDER_FAILURE_MESSAGE.to_owned()
        } else {
            message
        },
        code,
        retryable: if request_too_large {
            Some(false)
        } else {
            input.retryable
        },
        reset_at,
        verification_url,
    }
}

/// Only Google's own account-verification continuation pages may be offered as a link.
fn is_google_account_verification_url(url: &str) -> bool {
    if url.encode_utf16().count() > 4_096 || url.trim() != url {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://accounts.google.com/") else {
        return false;
    };
    let rest = rest.strip_prefix("v3/").unwrap_or(rest);
    rest.strip_prefix("signin/continue?").is_some_and(|query| {
        !query.is_empty()
            && !query
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '\\' || c == '#')
    })
}

pub struct FailureTurnItemInput<'a> {
    /// Defaults to the turn's single failure row.
    pub id: Option<TurnItemId>,
    pub driver: &'a ProviderDriverKind,
    pub thread_id: &'a ThreadId,
    pub run_id: Option<&'a RunId>,
    pub node_id: Option<&'a NodeId>,
    pub provider_thread_id: &'a ProviderThreadId,
    pub provider_turn_id: &'a ProviderTurnId,
    pub item_ordinal: u64,
    pub failure: &'a OrchestrationV2ProviderFailure,
    pub retry: Option<&'a OrchestrationV2ProviderRetry>,
}

fn failure_item_id(input: &FailureTurnItemInput<'_>) -> TurnItemId {
    input.id.clone().unwrap_or_else(|| {
        ids::turn_item_from_provider_item(
            input.driver,
            &format!("terminal-failure:{}", input.provider_turn_id),
        )
    })
}

fn failure_title(failure: &OrchestrationV2ProviderFailure) -> &'static str {
    if failure.class == OrchestrationV2ProviderFailureClass::UsageLimit {
        "Usage limit reached"
    } else {
        "Provider error"
    }
}

fn error_item(
    input: &FailureTurnItemInput<'_>,
    status: &str,
    title: &str,
    started_at: &str,
    completed_at: Option<&str>,
    updated_at: &str,
) -> OrchestrationV2TurnItem {
    let mut value = json!({
        "id": failure_item_id(input),
        "threadId": input.thread_id,
        "runId": input.run_id,
        "nodeId": input.node_id,
        "providerThreadId": input.provider_thread_id,
        "providerTurnId": input.provider_turn_id,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": input.item_ordinal,
        "status": status,
        "title": title,
        "startedAt": started_at,
        "completedAt": completed_at,
        "updatedAt": updated_at,
        "type": "error",
        "failure": input.failure,
    });
    if let Some(retry) = input.retry {
        value["retry"] = serde_json::to_value(retry).unwrap_or(Value::Null);
    }
    serde_json::from_value(value).expect("error turn item matches the contract")
}

pub fn make_provider_failure_turn_item(
    input: FailureTurnItemInput<'_>,
    retry_started_at: Option<&DateTimeUtc>,
    occurred_at: &DateTimeUtc,
) -> OrchestrationV2TurnItem {
    error_item(
        &input,
        "failed",
        failure_title(input.failure),
        retry_started_at.unwrap_or(occurred_at),
        Some(occurred_at),
        occurred_at,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryItemStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
    Cancelled,
}

impl RetryItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Cancelled => "cancelled",
        }
    }
}

pub fn make_provider_retry_turn_item(
    input: FailureTurnItemInput<'_>,
    status: RetryItemStatus,
    started_at: &DateTimeUtc,
    updated_at: &DateTimeUtc,
) -> OrchestrationV2TurnItem {
    let title = match status {
        RetryItemStatus::Running => "Provider retry",
        RetryItemStatus::Completed => "Provider recovered",
        RetryItemStatus::Failed => failure_title(input.failure),
        RetryItemStatus::Interrupted | RetryItemStatus::Cancelled => "Provider retry stopped",
    };
    let completed = status != RetryItemStatus::Running;
    error_item(
        &input,
        status.as_str(),
        title,
        started_at,
        completed.then_some(updated_at.as_str()),
        updated_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_too_large_is_curated_and_not_retryable() {
        for message in [
            "413 Request Entity Too Large",
            "API Error: 413 {\"error\":...}",
            "status 413",
            "upstream said Payload Too Large",
        ] {
            let failure = make_provider_failure(ProviderFailureInput {
                message: Some(message.to_owned()),
                retryable: Some(true),
                ..Default::default()
            });
            assert_eq!(failure.message, REQUEST_TOO_LARGE_MESSAGE, "{message}");
            assert_eq!(failure.retryable, Some(false));
        }
        let failure = make_provider_failure(ProviderFailureInput {
            message: Some("code 4130 happened".to_owned()),
            ..Default::default()
        });
        assert_eq!(failure.message, "code 4130 happened");
    }

    #[test]
    fn reset_at_only_survives_for_usage_limits() {
        let usage = make_provider_failure(ProviderFailureInput {
            class: Some(OrchestrationV2ProviderFailureClass::UsageLimit),
            reset_at: Some("2026-02-01T00:00:00Z".to_owned()),
            ..Default::default()
        });
        assert_eq!(
            usage.reset_at,
            Some(Some("2026-02-01T00:00:00.000Z".to_owned()))
        );
        let other = make_provider_failure(ProviderFailureInput {
            class: Some(OrchestrationV2ProviderFailureClass::ProviderError),
            reset_at: Some("2026-02-01T00:00:00Z".to_owned()),
            ..Default::default()
        });
        assert_eq!(other.reset_at, None);
        assert_eq!(other.message, DEFAULT_PROVIDER_FAILURE_MESSAGE);
    }

    #[test]
    fn failure_item_uses_the_single_terminal_failure_row() {
        let driver = ProviderDriverKind::new("pi");
        let failure = make_provider_failure(ProviderFailureInput {
            message: Some("boom".into()),
            class: Some(OrchestrationV2ProviderFailureClass::UsageLimit),
            ..Default::default()
        });
        let item = make_provider_failure_turn_item(
            FailureTurnItemInput {
                id: None,
                driver: &driver,
                thread_id: &ThreadId::new("t"),
                run_id: None,
                node_id: None,
                provider_thread_id: &ProviderThreadId::new("pt"),
                provider_turn_id: &ProviderTurnId::new("turn-1"),
                item_ordinal: 3,
                failure: &failure,
                retry: None,
            },
            None,
            &"2026-01-01T00:00:00.000Z".to_owned(),
        );
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(
            json["id"],
            "turn-item:provider:pi:native-item:terminal-failure%3Aturn-1"
        );
        assert_eq!(json["title"], "Usage limit reached");
        assert_eq!(json["status"], "failed");
    }
}
