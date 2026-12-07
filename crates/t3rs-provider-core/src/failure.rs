//! Provider failure classification, redaction and failure turn items.
//! Port of upstream `failure.ts`.
//!
//! Only curated text reaches users: the message of a domain error T3 raised itself, or a
//! generic category message. Arbitrary provider or defect text is never shown.

use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use regex::{Captures, Regex};
use t3rs_contracts::{
    ErrorLiteral, NodeId, OrchestrationV2ProviderFailure, OrchestrationV2ProviderFailureClass,
    OrchestrationV2ProviderRetry, OrchestrationV2TurnItemError, OrchestrationV2TurnItemStatus,
    ProviderDriverKind, ProviderThreadId, ProviderTurnId, RunId, ThreadId, TurnItemId,
};

use crate::adapter::ProviderAdapterFailureReason;
use crate::cause::ErrorCause;
use crate::ids::turn_item_from_provider_item;
use crate::time::normalize_iso;

pub const CONTEXT_HANDOFF_BUDGET_MESSAGE: &str = "The request leaves too little context for a provider handoff. Shorten the request or use a larger-context model; the current request has not been truncated.";
pub const CONTEXT_HANDOFF_BACKGROUND_WORK_MESSAGE: &str = "The target provider still has background work running. Wait for it to finish or stop it before retrying the handoff.";

/// The request leaves too little context for a provider handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{CONTEXT_HANDOFF_BUDGET_MESSAGE}")]
pub struct ContextHandoffBudgetError;

/// The target provider still has background work running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{CONTEXT_HANDOFF_BACKGROUND_WORK_MESSAGE}")]
pub struct ContextHandoffBackgroundWorkError;

impl From<ContextHandoffBudgetError> for ErrorCause {
    fn from(error: ContextHandoffBudgetError) -> Self {
        ErrorCause::tagged("ContextHandoffBudgetError").with_message(error.to_string())
    }
}

impl From<ContextHandoffBackgroundWorkError> for ErrorCause {
    fn from(error: ContextHandoffBackgroundWorkError) -> Self {
        ErrorCause::tagged("ContextHandoffBackgroundWorkError").with_message(error.to_string())
    }
}

pub const MAX_PROVIDER_FAILURE_MESSAGE_LENGTH: usize = 4_096;
const MAX_PROVIDER_FAILURE_CODE_LENGTH: usize = 128;
const DEFAULT_PROVIDER_FAILURE_MESSAGE: &str = "Provider turn failed.";

/// Longest a provider retry may run before the adapter fails the turn.
pub const PROVIDER_RETRY_BUDGET_MS: u64 = 10 * 60 * 1000;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

// Gateways answer an oversized body with a 413 page; resending the same history fails identically.
static REQUEST_TOO_LARGE_STATUS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^\s*(?:(?:API Error|Error|HTTP|status)(?:\s*:)?\s*)?413\b"));
static REQUEST_TOO_LARGE_REASON: LazyLock<Regex> =
    LazyLock::new(|| re(r"\b(?:Request Entity|Payload|Content) Too Large\b"));
const REQUEST_TOO_LARGE_MESSAGE: &str = "This thread's request is too large for the provider (HTTP 413), so retrying fails the same way. Start a fresh session with /clear, or continue in a new thread.";

fn category(tag: &str) -> Option<(&'static str, &'static str)> {
    Some(match tag {
        "ProviderAdapterTurnStartError" => (
            "The provider could not start this turn",
            "Retry the turn; if it keeps failing, check the provider setup and server logs.",
        ),
        "ProviderAdapterEventStreamError" => (
            "The provider event stream closed unexpectedly",
            "Retry the turn; if it keeps failing, check the provider and server logs.",
        ),
        "ProviderAdapterOpenSessionError" => (
            "The provider session could not be opened",
            "Check that the provider is installed and signed in, then retry the turn.",
        ),
        "ProviderAdapterResumeThreadError" => (
            "The provider conversation could not be resumed",
            "Retry the turn; if it keeps failing, check the provider and server logs.",
        ),
        _ => return None,
    })
}

// macOS privacy protection (TCC) refuses a CLI the project folder with EPERM.
static PERMISSION_DENIED_OUTPUT: LazyLock<Regex> =
    LazyLock::new(|| re(r"\bEPERM\b|Operation not permitted"));

/// What to do after a provider CLI exits on its own. Only recognises the output; the
/// output itself stays out of the message.
pub fn provider_process_exit_guidance(output: Option<&str>) -> &'static str {
    if output.is_some_and(|output| PERMISSION_DENIED_OUTPUT.is_match(output)) {
        "It was denied access to a file or folder (EPERM). On macOS, allow T3 Code under System Settings > Privacy & Security > Files and Folders, or move the project out of Desktop, Documents, or Downloads, then retry the turn."
    } else {
        "Check the server logs for the provider's output, then retry the turn."
    }
}

// codex_protocol::protocol::validate_thread_goal_objective
static CODEX_GOAL_VALIDATION_MESSAGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^goal objective must (?:not be empty|be at most \d{1,6} characters)$"));
// OpenCode's /goal command rejecting an objective longer than it accepts.
static OPENCODE_GOAL_LENGTH_REJECTION: LazyLock<Regex> =
    LazyLock::new(|| re(r"^A goal objective is limited to \d{1,6} characters \(got \d{1,9}\)\.$"));
// codex_config::ConstraintError::InvalidValue for a managed requirements.toml or cloud policy.
static CODEX_ACCESS_REQUIREMENT_REJECTION: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"invalid value for `(approval_policy|sandbox_mode)`: `([A-Za-z]{1,32})(?:\([^`]{0,512}\)| \{[^`]{0,512}\})?` is not in the allowed set ",
    )
});
static SIGNAL_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^SIG[A-Z0-9]{1,16}$"));

fn failure_reason_text(reason: ProviderAdapterFailureReason) -> &'static str {
    match reason {
        ProviderAdapterFailureReason::PreviousTurnActive => "the previous turn is still running",
        ProviderAdapterFailureReason::AttachmentUnreadable => "an attachment could not be read",
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Curated {
    known: Option<String>,
    category: Option<String>,
}

// Only the structured status; stderr and the spawner cause can carry provider output.
fn process_exit_status(exited: &ErrorCause) -> String {
    if let Some(signal) = exited.str_field("signal") {
        if SIGNAL_NAME.is_match(signal) {
            return format!(" after signal {signal}");
        }
    }
    match exited.field("code").and_then(|code| code.as_i64()) {
        Some(code) => format!(" with code {code}"),
        None => String::new(),
    }
}

/// Walks a cause chain for curated text without reading arbitrary provider defect text.
fn curated_cause_messages(cause: Option<&ErrorCause>) -> Curated {
    let mut current: Option<(&'static str, &'static str)> = None;
    let mut reason: Option<&'static str> = None;
    let category_message = |category: Option<(&str, &str)>, reason: Option<&str>| {
        category.map(|(summary, guidance)| match reason {
            Some(reason) => format!("{summary}: {reason}. {guidance}"),
            None => format!("{summary}. {guidance}"),
        })
    };
    let Some(cause) = cause else {
        return Curated::default();
    };
    for link in cause.chain() {
        let Some(tag) = link.tag() else {
            // An untagged link is foreign text; keep walking inward for tagged ones.
            continue;
        };
        let known = |known: Option<String>| Curated {
            known,
            category: category_message(current, reason),
        };
        match tag {
            "ContextHandoffBudgetError" => {
                return known(Some(CONTEXT_HANDOFF_BUDGET_MESSAGE.to_owned()))
            }
            "ContextHandoffBackgroundWorkError" => {
                return known(Some(CONTEXT_HANDOFF_BACKGROUND_WORK_MESSAGE.to_owned()))
            }
            "AcpModelSelectionError"
            | "ClaudeBackgroundWorkBlocksQueryReplacementError"
            | "ClaudeAppendSystemPromptFileError"
            | "ClaudeAppendSystemPromptMissingValueError"
            | "ClaudeSettingsLaunchArgError"
            | "ClaudeMcpRegistrationTimeoutError"
            | "ClaudeCodeRootRefusalError"
            | "ClaudeCodeStartupExitError"
            | "ClaudeConversationNotFoundError"
            | "CursorModelUnavailableError"
            | "CodexGoalObjectiveTooLongError"
            | "CodexAppServerUnresponsiveError"
            | "CodexAppServerRetiredError"
            | "ProviderSetupError"
            | "ProviderAdapterThreadInUseError"
            | "ProviderCompactionUnsupportedError" => {
                return known(link.message().map(str::to_owned))
            }
            "CodexAppServerRequestError" => {
                // Only Codex's fixed-shape goal validation and managed-requirements text is
                // actionable and safe to show; other request error text stays hidden.
                if let Some(rejection) = link.message() {
                    if link.str_field("method") == Some("thread/goal/set")
                        && CODEX_GOAL_VALIDATION_MESSAGE.is_match(rejection)
                    {
                        return known(Some(format!("Codex rejected the goal: {rejection}.")));
                    }
                    if let Some(access) = CODEX_ACCESS_REQUIREMENT_REJECTION.captures(rejection) {
                        return known(Some(format!(
                            "Codex's managed requirements do not allow `{}` `{}`, which this thread's access mode uses. Switch the thread to an access mode the policy allows.",
                            &access[1], &access[2]
                        )));
                    }
                }
            }
            "CommandExecutionError" => {
                // Only OpenCode's fixed-shape goal text is shown; other command output stays hidden.
                if let (Some("goal"), Some(rejection)) = (link.str_field("command"), link.message())
                {
                    if OPENCODE_GOAL_LENGTH_REJECTION.is_match(rejection) {
                        return known(Some(format!(
                            "OpenCode rejected the goal: {rejection} Shorten it and send /goal again."
                        )));
                    }
                    if rejection == "No paused goal to resume." {
                        return known(Some("OpenCode has no paused goal to resume.".to_owned()));
                    }
                }
            }
            "AcpProcessExitedError" | "CodexAppServerProcessExitedError" => {
                let exit = format!("provider process exited{}", process_exit_status(link));
                let stage = match current {
                    None => format!("The {exit}"),
                    Some((summary, _)) => format!("{summary}: the {exit}"),
                };
                let guidance = provider_process_exit_guidance(link.str_field("stderr"));
                return known(Some(format!("{stage}. {guidance}")));
            }
            // ACP reserves -32000 for auth_required; the agent's own text is not shown.
            "AcpRequestError" => {
                if link.field("code").and_then(|code| code.as_i64()) == Some(-32000) {
                    return known(Some("The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.".to_owned()));
                }
            }
            "ContextHandoffDeliveryUncertainError" => {
                return known(Some("T3 could not confirm whether conversation history reached the provider. Retry the turn to recover the session.".to_owned()));
            }
            "ProviderAdapterProtocolError" => {
                if current.is_some() && reason.is_none() {
                    reason = link
                        .str_field("reason")
                        .and_then(ProviderAdapterFailureReason::parse)
                        .map(failure_reason_text);
                }
            }
            _ => {}
        }
        if let Some(next) = category(tag) {
            current = Some(next);
            reason = None;
        }
    }
    Curated {
        known: None,
        category: category_message(current, reason),
    }
}

/// The curated message of a domain error in a failure's cause chain, if any. Callers that
/// pass their own `message` to [`make_provider_failure`] check it first, so a known reason
/// is not hidden behind a wrapper's text.
pub fn known_provider_failure_message(cause: &ErrorCause) -> Option<String> {
    curated_cause_messages(Some(cause)).known
}

fn redact_url(candidate: &str) -> String {
    let trimmed = candidate.trim_end_matches([')', ',', '.', ';', '!', '?']);
    let trailing = &candidate[trimmed.len()..];
    match url::Url::parse(trimmed) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            format!("{url}{trailing}")
        }
        Err(_) => "[REDACTED_URL]".to_owned(),
    }
}

fn replace_unsafe_control_characters(value: &str) -> String {
    value
        .chars()
        .map(|character| match character as u32 {
            0x00..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f => ' ',
            _ => character,
        })
        .collect()
}

const CREDENTIAL_WORD: &str =
    r"(?:access[_-]?token|api[_-]?key|authorization|credential|password|secret|token)";

static URL: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)\bhttps?://[^\s<>"']+"#));
static AUTH_SCHEME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b(Bearer|Basic)\s+[^\s,;]+"));
static QUOTED_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(["'][\w-]*{CREDENTIAL_WORD}["']\s*:\s*["'])[^"']*(["'])"#
    ))
});
static BARE_CREDENTIAL: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(&format!(
        r#"(?i)((?<![\w-])[\w-]*{CREDENTIAL_WORD}\b\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)"#
    ))
    .expect("valid regex")
});
static SECRET_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"\bsk-[A-Za-z0-9_-]{16,}\b"));

/// Removes credentials, URL secrets and control characters from diagnostic text.
pub fn redact_provider_failure_text(value: &str) -> String {
    let text = replace_unsafe_control_characters(value);
    let text = URL.replace_all(&text, |captures: &Captures<'_>| redact_url(&captures[0]));
    let text = AUTH_SCHEME.replace_all(&text, "$1 [REDACTED]");
    let text = QUOTED_CREDENTIAL.replace_all(&text, "${1}[REDACTED]${2}");
    let text = BARE_CREDENTIAL.replace_all(&text, "${1}[REDACTED]");
    let text = SECRET_KEY.replace_all(&text, "[REDACTED]");
    text.trim().to_owned()
}

/// Redacts, then truncates to `max_length` UTF-16 units (the wire limit) with an ellipsis.
fn bounded_text(value: &str, max_length: usize) -> String {
    let redacted = redact_provider_failure_text(value);
    if redacted.encode_utf16().count() <= max_length {
        return redacted;
    }
    let budget = max_length.saturating_sub(1);
    let mut used = 0;
    let mut bounded = String::new();
    for character in redacted.chars() {
        let units = character.len_utf16();
        if used + units > budget {
            break;
        }
        used += units;
        bounded.push(character);
    }
    bounded.push('…');
    bounded
}

static GOOGLE_VERIFICATION_URL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^https://accounts\.google\.com/(?:v3/)?signin/continue\?[^\s\p{Cc}\\#]+$")
});

fn trusted_verification_url(value: Option<&str>) -> Option<String> {
    let value = value?;
    (!value.is_empty()
        && value == value.trim()
        && value.encode_utf16().count() <= 4_096
        && GOOGLE_VERIFICATION_URL.is_match(value))
    .then(|| value.to_owned())
}

/// Input to [`make_provider_failure`]. Every field is optional.
#[derive(Debug, Clone, Default)]
pub struct ProviderFailureInput<'a> {
    pub cause: Option<&'a ErrorCause>,
    pub message: Option<&'a str>,
    pub code: Option<&'a str>,
    pub class: Option<OrchestrationV2ProviderFailureClass>,
    pub retryable: Option<bool>,
    pub reset_at: Option<&'a str>,
    pub verification_url: Option<&'a str>,
}

pub fn make_provider_failure(input: ProviderFailureInput<'_>) -> OrchestrationV2ProviderFailure {
    let curated = curated_cause_messages(input.cause);
    let request_too_large = input.message.is_some_and(|message| {
        REQUEST_TOO_LARGE_STATUS.is_match(message) || REQUEST_TOO_LARGE_REASON.is_match(message)
    });
    let raw_message = if request_too_large {
        REQUEST_TOO_LARGE_MESSAGE.to_owned()
    } else {
        input
            .message
            .map(str::to_owned)
            .or(curated.known)
            .or(curated.category)
            .unwrap_or_else(|| DEFAULT_PROVIDER_FAILURE_MESSAGE.to_owned())
    };
    let message = bounded_text(&raw_message, MAX_PROVIDER_FAILURE_MESSAGE_LENGTH);
    let code = input
        .code
        .or_else(|| input.cause.and_then(|cause| cause.str_field("code")))
        .map(|code| bounded_text(code, MAX_PROVIDER_FAILURE_CODE_LENGTH))
        .filter(|code| !code.is_empty());
    let is_usage_limit = input.class == Some(OrchestrationV2ProviderFailureClass::UsageLimit);
    let reset_at = input
        .reset_at
        .filter(|_| is_usage_limit)
        .and_then(normalize_iso);

    OrchestrationV2ProviderFailure {
        class: input
            .class
            .unwrap_or(OrchestrationV2ProviderFailureClass::UnknownValue),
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
        reset_at: reset_at.map(Some),
        verification_url: trusted_verification_url(input.verification_url),
    }
}

/// The fields shared by the failure and retry rows of a provider turn.
#[derive(Debug, Clone)]
pub struct FailureTurnItemInput {
    /// Defaults to the turn's single failure row.
    pub id: Option<TurnItemId>,
    pub driver: ProviderDriverKind,
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub provider_thread_id: ProviderThreadId,
    pub provider_turn_id: ProviderTurnId,
    pub item_ordinal: u64,
    pub failure: OrchestrationV2ProviderFailure,
}

impl FailureTurnItemInput {
    fn item(
        self,
        status: OrchestrationV2TurnItemStatus,
        title: &str,
        started_at: String,
        completed_at: Option<String>,
        updated_at: String,
        retry: Option<OrchestrationV2ProviderRetry>,
    ) -> OrchestrationV2TurnItemError {
        OrchestrationV2TurnItemError {
            deferred_work: None,
            tool_non_execution_kind: None,
            tool_surface: None,
            tool_icon: None,
            tool_source: None,
            id: self.id.unwrap_or_else(|| {
                turn_item_from_provider_item(
                    &self.driver,
                    &format!("terminal-failure:{}", self.provider_turn_id),
                )
            }),
            thread_id: self.thread_id,
            run_id: self.run_id,
            node_id: self.node_id,
            provider_thread_id: Some(self.provider_thread_id),
            provider_turn_id: Some(self.provider_turn_id),
            native_item_ref: None,
            parent_item_id: None,
            ordinal: self.item_ordinal,
            status,
            title: Some(title.to_owned()),
            started_at: Some(started_at),
            completed_at,
            updated_at,
            r#type: ErrorLiteral,
            failure: self.failure,
            retry,
        }
    }

    fn failure_title(&self) -> &'static str {
        if self.failure.class == OrchestrationV2ProviderFailureClass::UsageLimit {
            "Usage limit reached"
        } else {
            "Provider error"
        }
    }
}

/// The terminal failure row of a provider turn.
pub fn make_provider_failure_turn_item(
    input: FailureTurnItemInput,
    retry: Option<OrchestrationV2ProviderRetry>,
    retry_started_at: Option<String>,
    occurred_at: String,
) -> OrchestrationV2TurnItemError {
    let title = input.failure_title();
    input.item(
        OrchestrationV2TurnItemStatus::Failed,
        title,
        retry_started_at.unwrap_or_else(|| occurred_at.clone()),
        Some(occurred_at.clone()),
        occurred_at,
        retry,
    )
}

/// The row tracking a provider's own retries. `status` is one of running, completed,
/// failed, interrupted or cancelled.
pub fn make_provider_retry_turn_item(
    input: FailureTurnItemInput,
    retry: OrchestrationV2ProviderRetry,
    status: OrchestrationV2TurnItemStatus,
    started_at: String,
    updated_at: String,
) -> OrchestrationV2TurnItemError {
    let title = match status {
        OrchestrationV2TurnItemStatus::Completed => "Provider recovered",
        OrchestrationV2TurnItemStatus::Failed => input.failure_title(),
        OrchestrationV2TurnItemStatus::Interrupted | OrchestrationV2TurnItemStatus::Cancelled => {
            "Provider retry stopped"
        }
        _ => "Provider retry",
    };
    let completed = status != OrchestrationV2TurnItemStatus::Running;
    input.item(
        status,
        title,
        started_at,
        completed.then(|| updated_at.clone()),
        updated_at,
        Some(retry),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::ProviderAdapterError;
    use t3rs_contracts::ProviderSessionId;

    fn message_only(message: &str) -> ProviderFailureInput<'_> {
        ProviderFailureInput {
            message: Some(message),
            ..Default::default()
        }
    }

    #[test]
    fn redacts_credentials_and_url_secrets() {
        let failure = make_provider_failure(ProviderFailureInput {
            message: Some(
                r#"request failed: Authorization: Bearer bearer-secret https://user:pass@example.test/path?access_token=url-secret#fragment {"token":"json-secret"} api_key=key-secret sk-abcdefghijklmnop"#,
            ),
            code: Some("provider_rejected"),
            class: Some(OrchestrationV2ProviderFailureClass::ProviderError),
            ..Default::default()
        });
        assert_eq!(failure.code.as_deref(), Some("provider_rejected"));
        assert!(failure.message.contains("[REDACTED]"));
        assert!(failure.message.contains("https://example.test/path"));
        for secret in [
            "bearer-secret",
            "user:pass",
            "url-secret",
            "json-secret",
            "key-secret",
            "sk-abcdefghijklmnop",
        ] {
            assert!(!failure.message.contains(secret), "{secret} leaked");
        }
    }

    #[test]
    fn redacts_keys_ending_in_a_credential_word() {
        let failure = make_provider_failure(ProviderFailureInput {
            code: Some(r#"{"refresh_token":"code value"}"#),
            message: Some(
                r#"oauth refresh failed: client_secret=client-value refresh_token=refresh-value {"client_secret":"json-value"} clientSecret: camel-value X-Auth-Token: header-value max_tokens=4096"#,
            ),
            ..Default::default()
        });
        assert_eq!(
            failure.code.as_deref(),
            Some(r#"{"refresh_token":"[REDACTED]"}"#)
        );
        assert_eq!(
            failure.message,
            r#"oauth refresh failed: client_secret=[REDACTED] refresh_token=[REDACTED] {"client_secret":"[REDACTED]"} clientSecret: [REDACTED] X-Auth-Token: [REDACTED] max_tokens=4096"#
        );
    }

    #[test]
    fn oversized_request_is_not_retryable() {
        for message in [
            "413 <html>\n<head><title>413 Request Entity Too Large</title></head></html>",
            "unexpected status 413 Payload Too Large: request body exceeds the limit",
            r#"API Error: 413 {"type":"error","error":{"type":"request_too_large"}}"#,
        ] {
            let failure = make_provider_failure(ProviderFailureInput {
                message: Some(message),
                class: Some(OrchestrationV2ProviderFailureClass::ProviderError),
                retryable: Some(true),
                ..Default::default()
            });
            assert_eq!(failure.retryable, Some(false));
            assert_eq!(failure.message, REQUEST_TOO_LARGE_MESSAGE);
        }
        for message in [
            "Request too large for gpt-4o on tokens per min (TPM): Limit 30000, Requested 41300.",
            "Rate limited after 413 requests.",
            "Tool result content too large to return.",
        ] {
            let failure = make_provider_failure(ProviderFailureInput {
                retryable: Some(true),
                ..message_only(message)
            });
            assert_eq!(failure.message, message);
            assert_eq!(failure.retryable, Some(true));
        }
    }

    #[test]
    fn arbitrary_cause_text_is_hidden_and_explicit_messages_kept() {
        let cause = ErrorCause::opaque("Adapter failed")
            .with_cause(ErrorCause::opaque("Session expired. Sign in again."));
        assert_eq!(
            make_provider_failure(ProviderFailureInput {
                cause: Some(&cause),
                ..Default::default()
            })
            .message,
            "Provider turn failed."
        );
        assert_eq!(
            make_provider_failure(ProviderFailureInput {
                cause: Some(&cause),
                ..message_only("Provider connection closed.")
            })
            .message,
            "Provider connection closed."
        );
    }

    fn turn_start(cause: ErrorCause) -> ErrorCause {
        ProviderAdapterError::TurnStart {
            driver: ProviderDriverKind::new("codex"),
            thread_id: ThreadId::new("thread:handoff-error"),
            provider_thread_id: ProviderThreadId::new("provider-thread:handoff-error"),
            run_id: RunId::new("run:handoff-error"),
            cause: Some(cause),
            refused_before_prompt: false,
        }
        .to_cause()
    }

    fn message_of(cause: &ErrorCause) -> String {
        make_provider_failure(ProviderFailureInput {
            cause: Some(cause),
            ..Default::default()
        })
        .message
    }

    #[test]
    fn actionable_t3_errors_survive_turn_start_wrapping() {
        assert_eq!(
            message_of(&turn_start(ContextHandoffBudgetError.into())),
            CONTEXT_HANDOFF_BUDGET_MESSAGE
        );
        assert_eq!(
            message_of(&turn_start(ContextHandoffBackgroundWorkError.into())),
            CONTEXT_HANDOFF_BACKGROUND_WORK_MESSAGE
        );
        let setup = ErrorCause::tagged("ProviderSetupError")
            .with_message("Codex 0.144.3 does not work with this T3 Code release.");
        assert_eq!(
            message_of(&turn_start(setup)),
            "Codex 0.144.3 does not work with this T3 Code release."
        );
        let unanswered = ErrorCause::tagged("CodexAppServerUnresponsiveError")
            .with_message("Codex app-server did not answer turn/start within 2 minutes.");
        let stream = ErrorCause::tagged("ProviderAdapterEventStreamError").with_cause(unanswered);
        assert_eq!(
            message_of(&stream),
            "Codex app-server did not answer turn/start within 2 minutes."
        );
    }

    #[test]
    fn sign_in_guidance_only_for_acp_auth_required() {
        let open = |code: i64| {
            ErrorCause::tagged("ProviderSessionOpenError").with_cause(
                ProviderAdapterError::OpenSession {
                    driver: ProviderDriverKind::new("acpRegistry"),
                    provider_session_id: ProviderSessionId::new("provider-session:private-id"),
                    requires_sign_in: false,
                    cause: Some(
                        ErrorCause::tagged("AcpRequestError")
                            .with_field("code", code)
                            .with_field("errorMessage", "Private agent text"),
                    ),
                }
                .to_cause(),
            )
        };
        assert_eq!(
            message_of(&open(-32000)),
            "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn."
        );
        assert_eq!(known_provider_failure_message(&open(-32603)), None);
    }

    #[test]
    fn codex_managed_requirement_rejections_are_curated() {
        let rejection = |message: &str| {
            turn_start(
                ErrorCause::tagged("CodexAppServerRequestError")
                    .with_field("method", "turn/start")
                    .with_message(message),
            )
        };
        assert_eq!(
            message_of(&rejection("invalid thread settings override: invalid value for `approval_policy`: `Never` is not in the allowed set [OnRequest, UnlessTrusted]")),
            "Codex's managed requirements do not allow `approval_policy` `Never`, which this thread's access mode uses. Switch the thread to an access mode the policy allows."
        );
        assert_eq!(
            message_of(&rejection("invalid thread settings override: invalid value for `approval_policy`: `Granular(GranularApprovalConfig { sandbox_approval: false })` is not in the allowed set [Never, OnRequest, UnlessTrusted]")),
            "Codex's managed requirements do not allow `approval_policy` `Granular`, which this thread's access mode uses. Switch the thread to an access mode the policy allows."
        );
        let sandbox = message_of(&rejection(
            r#"invalid thread settings override: invalid value for `sandbox_mode`: `WorkspaceWrite { writable_roots: ["/private/secret"] }` is not in the allowed set [ReadOnly]"#,
        ));
        assert!(sandbox.contains("`sandbox_mode` `WorkspaceWrite`"));
        assert!(!sandbox.contains("/private/secret"));
        assert_eq!(
            known_provider_failure_message(&rejection(
                "unrelated internal codex error with secret=xyz"
            )),
            None
        );
    }

    #[test]
    fn nested_defect_text_stays_hidden_inside_a_category() {
        let cause = ErrorCause::tagged("ProviderAdapterEventStreamError").with_cause(
            ErrorCause::opaque(format!(
                "Session rejected: Bearer nested-secret https://user:pass@example.test/path?token=secret {}",
                "x".repeat(5000)
            )),
        );
        let message = message_of(&cause);
        assert!(message.contains("provider event stream closed unexpectedly"));
        assert!(!message.contains("Session rejected:"));
        assert!(!message.contains("nested-secret"));
        assert!(message.len() < MAX_PROVIDER_FAILURE_MESSAGE_LENGTH);
    }

    #[test]
    fn category_names_fixed_protocol_reason_and_process_exit() {
        let busy = turn_start(
            ProviderAdapterError::Protocol {
                driver: ProviderDriverKind::new("codex"),
                detail: "private detail".into(),
                reason: Some(ProviderAdapterFailureReason::PreviousTurnActive),
                cause: None,
                payload: None,
            }
            .to_cause(),
        );
        assert_eq!(
            message_of(&busy),
            "The provider could not start this turn: the previous turn is still running. Retry the turn; if it keeps failing, check the provider setup and server logs."
        );
        let exited = turn_start(
            ErrorCause::tagged("AcpProcessExitedError")
                .with_field("code", 1)
                .with_field("stderr", "open: Operation not permitted"),
        );
        let message = message_of(&exited);
        assert!(message.starts_with(
            "The provider could not start this turn: the provider process exited with code 1. It was denied access"
        ));
        let signalled =
            ErrorCause::tagged("CodexAppServerProcessExitedError").with_field("signal", "SIGKILL");
        assert_eq!(
            message_of(&signalled),
            "The provider process exited after signal SIGKILL. Check the server logs for the provider's output, then retry the turn."
        );
    }

    #[test]
    fn only_trusted_google_verification_urls_are_kept() {
        for url in [
            "https://accounts.google.com/v3/signin/continue?plt=fixture&flowName=GlifWebSignIn",
            "https://accounts.google.com/signin/continue?sarp=1&scc=1&plt=fixture",
        ] {
            let failure = make_provider_failure(ProviderFailureInput {
                verification_url: Some(url),
                ..Default::default()
            });
            assert_eq!(failure.verification_url.as_deref(), Some(url));
        }
        for url in [
            "",
            "http://accounts.google.com/v3/signin/continue?plt=fixture",
            "https://accounts.google.com/v3/signin/continue?",
            "https://accounts.google.com/logout?continue=https://example.invalid",
            "https://accounts.google.com.example.invalid/v3/signin/continue?plt=fixture",
            "https://accounts.google.com/v3/signin/continue?plt=fixture#frag",
            "https://accounts.google.com/v3/signin/continue?plt=fixture\u{7}",
        ] {
            let failure = make_provider_failure(ProviderFailureInput {
                verification_url: Some(url),
                ..Default::default()
            });
            assert_eq!(failure.verification_url, None, "{url}");
        }
    }

    #[test]
    fn reset_time_only_for_usage_limits_and_long_text_is_bounded() {
        let limited = make_provider_failure(ProviderFailureInput {
            class: Some(OrchestrationV2ProviderFailureClass::UsageLimit),
            reset_at: Some("2026-06-22T14:00:00+02:00"),
            ..Default::default()
        });
        assert_eq!(
            limited.reset_at,
            Some(Some("2026-06-22T12:00:00.000Z".to_owned()))
        );
        let other = make_provider_failure(ProviderFailureInput {
            class: Some(OrchestrationV2ProviderFailureClass::ProviderError),
            reset_at: Some("2026-06-22T12:00:00.000Z"),
            ..Default::default()
        });
        assert_eq!(other.reset_at, None);
        let long = make_provider_failure(message_only(&"é".repeat(5000)));
        assert_eq!(
            long.message.chars().count(),
            MAX_PROVIDER_FAILURE_MESSAGE_LENGTH
        );
        assert!(long.message.ends_with('…'));
    }

    fn item_input(turn: &str, run: Option<&str>) -> FailureTurnItemInput {
        FailureTurnItemInput {
            id: None,
            driver: ProviderDriverKind::new("codex"),
            thread_id: ThreadId::new("thread:provider-failure-id"),
            run_id: run.map(RunId::new),
            node_id: None,
            provider_thread_id: ProviderThreadId::new("provider-thread:provider-failure-id"),
            provider_turn_id: ProviderTurnId::new(turn),
            item_ordinal: 101,
            failure: make_provider_failure(message_only("Provider failed")),
        }
    }

    #[test]
    fn failure_items_are_keyed_by_provider_turn() {
        let at = "2026-06-22T12:00:00.000Z".to_owned();
        let first = make_provider_failure_turn_item(
            item_input("turn:first", Some("run")),
            None,
            None,
            at.clone(),
        );
        let retried = make_provider_failure_turn_item(
            item_input("turn:second", Some("run")),
            None,
            None,
            at.clone(),
        );
        let fallback =
            make_provider_failure_turn_item(item_input("turn:first", None), None, None, at.clone());
        assert_ne!(first.id, retried.id);
        assert_eq!(first.id, fallback.id);
        assert_eq!(first.ordinal, 101);
        assert_eq!(first.title.as_deref(), Some("Provider error"));
        assert_eq!(first.completed_at, Some(at));
    }

    #[test]
    fn retry_items_title_follows_status() {
        let retry = OrchestrationV2ProviderRetry {
            attempt: 2,
            max_attempts: Some(5),
            retry_delay_ms: Some(1_000),
        };
        let at = "2026-06-22T12:00:00.000Z".to_owned();
        let running = make_provider_retry_turn_item(
            item_input("turn", None),
            retry.clone(),
            OrchestrationV2TurnItemStatus::Running,
            at.clone(),
            at.clone(),
        );
        assert_eq!(running.title.as_deref(), Some("Provider retry"));
        assert_eq!(running.completed_at, None);
        let recovered = make_provider_retry_turn_item(
            item_input("turn", None),
            retry.clone(),
            OrchestrationV2TurnItemStatus::Completed,
            at.clone(),
            at.clone(),
        );
        assert_eq!(recovered.title.as_deref(), Some("Provider recovered"));
        assert_eq!(recovered.id, running.id);
        let stopped = make_provider_retry_turn_item(
            item_input("turn", None),
            retry,
            OrchestrationV2TurnItemStatus::Interrupted,
            at.clone(),
            at.clone(),
        );
        assert_eq!(stopped.title.as_deref(), Some("Provider retry stopped"));
        assert_eq!(stopped.completed_at, Some(at));
    }
}
