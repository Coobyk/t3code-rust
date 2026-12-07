//! Interprets Claude `result` frames: terminal status and failure mapping.

use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use t3rs_contracts::{
    OrchestrationV2ProviderFailure, OrchestrationV2ProviderFailureClass,
    OrchestrationV2ProviderTurnStatus,
};

use crate::failure::{make_provider_failure, FailureInput};
use crate::time::format_iso;
use crate::tools::truncate_utf16;

pub const CLAUDE_CONVERSATION_NOT_FOUND: &str = "No conversation found with session ID:";
const CONTEXT_WINDOW_FULL_ERROR: &str =
    "Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread.";
/// Largest instant an ISO timestamp can represent.
const MAX_EPOCH_MS: f64 = 8.64e15;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ResultOrigin {
    pub kind: String,
}

/// The fields of a `result` frame the adapter reads.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ResultMessage {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub errors: Vec<Value>,
    #[serde(default)]
    pub terminal_reason: Option<String>,
    #[serde(default)]
    pub api_error_status: Option<f64>,
    #[serde(default)]
    pub num_turns: u64,
    #[serde(default)]
    pub origin: Option<ResultOrigin>,
    #[serde(default)]
    pub user_message_uuid: Option<String>,
    #[serde(default)]
    pub user_message_uuids: Option<Vec<Value>>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(default, rename = "modelUsage")]
    pub model_usage: Option<Value>,
    #[serde(default)]
    pub total_cost_usd: Option<f64>,
}

impl ResultMessage {
    pub fn from_value(value: &Value) -> Self {
        Self::deserialize(value).unwrap_or_default()
    }

    fn is_success(&self) -> bool {
        self.subtype == "success"
    }

    fn error_strings(&self) -> impl Iterator<Item = &str> {
        self.errors.iter().filter_map(Value::as_str)
    }

    fn status_is(&self, status: u16) -> bool {
        self.api_error_status == Some(f64::from(status))
    }
}

/// The first listed error meant for people; CLI telemetry is skipped.
fn result_user_facing_error(result: &ResultMessage) -> Option<&str> {
    if result.is_success() && !result.is_error {
        return None;
    }
    result
        .error_strings()
        .find(|error| !error.starts_with("[ede_diagnostic]"))
}

fn terminal_result_error(reason: Option<&str>, failure_hint: Option<&str>) -> Option<String> {
    let text = match reason? {
        "api_error" => failure_hint.unwrap_or("Claude gave up after repeated API errors."),
        "malformed_tool_use_exhausted" => "Claude gave up after repeated malformed tool calls.",
        "budget_exhausted" => "Claude stopped: the turn's token budget was exhausted.",
        "structured_output_retry_exhausted" => {
            "Claude could not produce the requested structured output."
        }
        "tool_deferred_unavailable" => {
            "Claude could not resume a deferred tool call: the tool is no longer available."
        }
        "turn_setup_failed" => "Claude could not start the turn.",
        // blocking_limit also means context exhaustion; only rate-limit evidence sets the hint.
        "blocking_limit" => failure_hint.unwrap_or(CONTEXT_WINDOW_FULL_ERROR),
        "rapid_refill_breaker" => {
            "Claude stopped: the context refilled too quickly after compaction."
        }
        "prompt_too_long" => CONTEXT_WINDOW_FULL_ERROR,
        "image_error" => "Claude stopped: an image in the conversation could not be processed.",
        "model_error" => "Claude stopped: the model returned an error.",
        _ => return None,
    };
    Some(text.to_owned())
}

fn is_overloaded(result: &ResultMessage) -> bool {
    result.is_success() && result.status_is(529)
}

pub fn is_active_steering_abort(result: &ResultMessage) -> bool {
    matches!(
        result.terminal_reason.as_deref(),
        Some("aborted_streaming" | "aborted_tools")
    )
}

pub fn terminal_status_from_result(
    result: &ResultMessage,
    failure_hint: Option<&str>,
) -> OrchestrationV2ProviderTurnStatus {
    use OrchestrationV2ProviderTurnStatus as Status;
    // Explicit abort reasons override success envelopes with is_error=false.
    if is_active_steering_abort(result) {
        return Status::Interrupted;
    }
    if result.is_success() {
        // The CLI can report API failures as subtype "success" with is_error set.
        let failed = is_overloaded(result)
            || result.status_is(429)
            || terminal_result_error(result.terminal_reason.as_deref(), failure_hint).is_some()
            || (result.is_error && failure_hint.is_some());
        return if failed {
            Status::Failed
        } else {
            Status::Completed
        };
    }
    let text = result
        .error_strings()
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    if text.contains("interrupt") {
        Status::Interrupted
    } else if text.contains("cancel") {
        Status::Cancelled
    } else {
        Status::Failed
    }
}

/// The prompt uuids a result says it answers.
pub fn echoed_prompt_uuids(result: &ResultMessage) -> Vec<&str> {
    if let Some(uuids) = &result.user_message_uuids {
        return uuids.iter().filter_map(Value::as_str).collect();
    }
    result.user_message_uuid.as_deref().into_iter().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptEchoMode {
    Unknown,
    Echoes,
}

/// Whether a result ends some other turn than the one waiting on `prompt_uuid`.
pub fn is_result_for_other_turn(
    result: &ResultMessage,
    prompt_uuid: &str,
    steer_uuids: &[String],
    echo_mode: PromptEchoMode,
) -> bool {
    let echoed = echoed_prompt_uuids(result);
    if !echoed.is_empty() {
        return !echoed
            .iter()
            .any(|uuid| *uuid == prompt_uuid || steer_uuids.iter().any(|steer| steer == uuid));
    }
    // Without an echo, non-human origin proves a foreign turn only on CLIs known to echo prompts.
    echo_mode != PromptEchoMode::Unknown
        && result
            .origin
            .as_ref()
            .is_some_and(|origin| origin.kind != "human")
}

pub fn is_task_notification_result(result: &ResultMessage) -> bool {
    result
        .origin
        .as_ref()
        .is_some_and(|origin| origin.kind == "task-notification")
}

/// Claude Code's `--resume` failure: the query exits right after it.
pub fn is_conversation_not_found(result: &ResultMessage) -> bool {
    !result.is_success()
        && result
            .error_strings()
            .any(|error| error.starts_with(CLAUDE_CONVERSATION_NOT_FOUND))
}

/// A session-task lifecycle result: it can precede a wake's real turn and ends no turn.
pub fn is_empty_task_notification_success(result: &ResultMessage) -> bool {
    is_task_notification_result(result)
        && result.is_success()
        && !result.is_error
        && result.num_turns == 0
        && result.result.is_empty()
        && terminal_status_from_result(result, None) == OrchestrationV2ProviderTurnStatus::Completed
}

pub fn usage_limit_reset_at(resets_at: Option<&Value>) -> Option<String> {
    let reset_ms = resets_at?.as_f64()? * 1000.0;
    (reset_ms.is_finite() && reset_ms > 0.0 && reset_ms < MAX_EPOCH_MS)
        .then(|| DateTime::<Utc>::from_timestamp_millis(reset_ms as i64))
        .flatten()
        .map(format_iso)
}

fn cooldown_reset_at(pattern: &Regex, text: &str, completed_at: DateTime<Utc>) -> Option<String> {
    let captures = pattern.captures(text)?;
    let part = |index: usize| {
        captures
            .get(index)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0)
    };
    let seconds = part(1)
        .checked_mul(3_600)?
        .checked_add(part(2).checked_mul(60)?)?
        .checked_add(part(3))?;
    if seconds <= 0 {
        return None;
    }
    let reset_ms = completed_at
        .timestamp_millis()
        .checked_add(seconds.checked_mul(1_000)?)?;
    ((reset_ms as f64) < MAX_EPOCH_MS)
        .then(|| DateTime::<Utc>::from_timestamp_millis(reset_ms))
        .flatten()
        .map(format_iso)
}

struct CooldownPatterns {
    gateway_503: Regex,
    proxy_reset: Regex,
    proxy_last_error: Regex,
    generic: Regex,
}

fn cooldown_patterns() -> &'static CooldownPatterns {
    static PATTERNS: OnceLock<CooldownPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let reset = r"\(reset after (?:(\d+)h ?)?(?:(\d+)m ?)?(?:(\d+)s)?\)";
        let cooling = r"^API Error: Request rejected \(429\) · All credentials for model [^\s()]+ are cooling down(?: via provider [^\s()]+)?";
        CooldownPatterns {
            gateway_503: Regex::new(&format!(
                r#"^API Error: 503 \[[^\]\r\n]+\] \[429\]: \{{"type":"error","error":\{{"type":"rate_limit_error",[^\r\n]*\}} {reset}"#
            ))
            .unwrap(),
            proxy_reset: Regex::new(&format!("{cooling} {reset}")).unwrap(),
            proxy_last_error: Regex::new(&format!(r"(?s){cooling} \(last error: .*\) {reset}"))
                .unwrap(),
            generic: Regex::new(reset).unwrap(),
        }
    })
}

/// The failure a result carries, or `None` for a clean completion.
pub fn provider_failure_from_result(
    result: &ResultMessage,
    received_at: DateTime<Utc>,
    failure_hint: Option<&str>,
    usage_limited: bool,
) -> Option<OrchestrationV2ProviderFailure> {
    use OrchestrationV2ProviderFailureClass as Class;
    let patterns = cooldown_patterns();
    let reason = result.terminal_reason.as_deref();
    if failure_hint.is_none()
        && result.is_success()
        && result.is_error
        && reason == Some("api_error")
        && result.status_is(503)
    {
        if let Some(reset_at) =
            cooldown_reset_at(&patterns.gateway_503, &result.result, received_at)
        {
            return Some(make_provider_failure(FailureInput {
                class: Some(Class::UsageLimit),
                message: Some("Claude API rate limit reached. Try again later."),
                code: Some("api_error_429"),
                retryable: Some(true),
                reset_at: Some(&reset_at),
            }));
        }
    }
    let class = if (result.is_success() && result.status_is(429)) || usage_limited {
        Class::UsageLimit
    } else {
        Class::ProviderError
    };
    let listed = result_user_facing_error(result);
    let api_error_message = (result.is_success()
        && reason == Some("api_error")
        && result.result.trim().starts_with("API Error:"))
    .then(|| {
        let bounded = make_provider_failure(FailureInput {
            message: Some(&result.result),
            ..Default::default()
        });
        truncate_utf16(&bounded.message, 500)
    });
    let structured = if is_overloaded(result) {
        Some("Claude API is overloaded (529). Try again shortly.".to_owned())
    } else if result.is_success() && result.status_is(429) {
        Some("Claude API rate limit reached. Try again later.".to_owned())
    } else {
        terminal_result_error(reason, failure_hint.or(api_error_message.as_deref()))
    };
    if !result.is_success() {
        let joined = result.error_strings().collect::<Vec<_>>().join("\n");
        return Some(make_provider_failure(FailureInput {
            message: Some(listed.or(structured.as_deref()).unwrap_or(&joined)),
            code: Some(&result.subtype),
            class: Some(class),
            ..Default::default()
        }));
    }
    if !result.is_error && structured.is_none() {
        return None;
    }
    // API-key sessions get no rate_limit_info, so a gateway's 429 carries its reset only as text.
    let reset_at = (result.status_is(429) && result.result.starts_with("API Error:"))
        .then(|| {
            // A proxy nests upstream errors in its message; only its own cooldown counts.
            if result
                .result
                .starts_with("API Error: Request rejected (429) · All credentials for model ")
            {
                cooldown_reset_at(&patterns.proxy_reset, &result.result, received_at).or_else(
                    || cooldown_reset_at(&patterns.proxy_last_error, &result.result, received_at),
                )
            } else {
                cooldown_reset_at(&patterns.generic, &result.result, received_at)
            }
        })
        .flatten();
    let code = match result.api_error_status {
        Some(status) => format!("api_error_{}", status.trunc() as i64),
        None => reason.unwrap_or("sdk_result_error").to_owned(),
    };
    Some(make_provider_failure(FailureInput {
        message: Some(
            listed
                .or(structured.as_deref())
                .or(failure_hint)
                .unwrap_or(&result.result),
        ),
        code: Some(&code),
        class: Some(class),
        retryable: (result.status_is(429) || result.status_is(529)).then_some(true),
        reset_at: reset_at.as_deref(),
    }))
}

/// The failure shown while Claude Code retries an API request.
pub fn provider_failure_from_api_retry(
    error: &str,
    error_status: Option<f64>,
) -> OrchestrationV2ProviderFailure {
    use OrchestrationV2ProviderFailureClass as Class;
    let code = match error_status {
        Some(status) => format!("api_error_{}", status.trunc() as i64),
        None => error.to_owned(),
    };
    make_provider_failure(FailureInput {
        message: Some(&format!("Claude API {}.", error.replace('_', " "))),
        code: Some(&code),
        class: Some(match error_status {
            Some(429.0) => Class::UsageLimit,
            Some(_) => Class::ProviderError,
            None => Class::TransportError,
        }),
        retryable: Some(true),
        reset_at: None,
    })
}

/// Orders dotted numeric versions; missing or non-numeric parts count as zero.
pub fn compare_semver(left: &str, right: &str) -> std::cmp::Ordering {
    let parts = |version: &str| -> Vec<u64> {
        version
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    let (left, right) = (parts(left), parts(right));
    (0..left.len().max(right.len()))
        .map(|index| {
            left.get(index)
                .copied()
                .unwrap_or(0)
                .cmp(&right.get(index).copied().unwrap_or(0))
        })
        .find(|ordering| ordering.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

/// Claude Code restores a resumed session's model ledger from this version on.
pub const RESUME_RESTORES_MODEL_LEDGER_VERSION: &str = "2.1.280";

pub fn resume_restores_model_ledger(version: Option<&str>) -> bool {
    version.is_some_and(|version| {
        compare_semver(version, RESUME_RESTORES_MODEL_LEDGER_VERSION).is_ge()
    })
}

/// The version a gateway sent in place of the session's own, when the session meets the
/// requirement itself.
pub fn rewritten_version(result: &ResultMessage, session_version: Option<&str>) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"^API Error: 400 Claude Code (\d+\.\d+\.\d+) does not support this model; version (\d+\.\d+\.\d+) or newer is required\.").unwrap()
    });
    if !result.is_success() || result.terminal_reason.as_deref() != Some("api_error") {
        return None;
    }
    let captures = pattern.captures(result.result.trim())?;
    let session = session_version?;
    (compare_semver(&captures[1], session).is_lt() && compare_semver(session, &captures[2]).is_ge())
        .then(|| captures[1].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use OrchestrationV2ProviderTurnStatus as Status;

    fn result(value: Value) -> ResultMessage {
        ResultMessage::from_value(&value)
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn terminal_status_covers_every_branch() {
        assert_eq!(
            terminal_status_from_result(&result(json!({"subtype": "success"})), None),
            Status::Completed
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "success", "terminal_reason": "aborted_tools"})),
                None
            ),
            Status::Interrupted
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "success", "api_error_status": 529})),
                None
            ),
            Status::Failed
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "success", "is_error": true})),
                None
            ),
            Status::Completed
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "success", "is_error": true})),
                Some("limit")
            ),
            Status::Failed
        );
        assert_eq!(
            terminal_status_from_result(
                &result(
                    json!({"subtype": "error_during_execution", "errors": ["Request was Interrupted"]})
                ),
                None
            ),
            Status::Interrupted
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "error_during_execution", "errors": ["cancelled"]})),
                None
            ),
            Status::Cancelled
        );
        assert_eq!(
            terminal_status_from_result(
                &result(json!({"subtype": "error_max_turns", "errors": []})),
                None
            ),
            Status::Failed
        );
    }

    #[test]
    fn clean_success_has_no_failure() {
        assert_eq!(
            provider_failure_from_result(
                &result(json!({"subtype": "success", "result": "ok"})),
                at(),
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn rate_limit_and_overload_are_retryable() {
        let limited = provider_failure_from_result(
            &result(
                json!({"subtype": "success", "is_error": true, "api_error_status": 429,
                "result": "API Error: 429 slow down (reset after 1h 2m 3s)"}),
            ),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            limited.class,
            OrchestrationV2ProviderFailureClass::UsageLimit
        );
        assert_eq!(limited.code.as_deref(), Some("api_error_429"));
        assert_eq!(limited.retryable, Some(true));
        assert_eq!(
            limited.reset_at,
            Some(Some("2026-01-01T01:02:03.000Z".to_owned()))
        );
        let overloaded = provider_failure_from_result(
            &result(json!({"subtype": "success", "is_error": true, "api_error_status": 529})),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            overloaded.message,
            "Claude API is overloaded (529). Try again shortly."
        );
        assert_eq!(
            overloaded.class,
            OrchestrationV2ProviderFailureClass::ProviderError
        );
    }

    #[test]
    fn gateway_503_wrapping_a_429_is_a_usage_limit() {
        let text = r#"API Error: 503 [gw] [429]: {"type":"error","error":{"type":"rate_limit_error","message":"x"}} (reset after 5m)"#;
        let failure = provider_failure_from_result(
            &result(
                json!({"subtype": "success", "is_error": true, "terminal_reason": "api_error",
                "api_error_status": 503, "result": text}),
            ),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            failure.class,
            OrchestrationV2ProviderFailureClass::UsageLimit
        );
        assert_eq!(
            failure.reset_at,
            Some(Some("2026-01-01T00:05:00.000Z".to_owned()))
        );
    }

    #[test]
    fn proxy_cooldown_ignores_nested_upstream_reset() {
        let text = "API Error: Request rejected (429) · All credentials for model opus are cooling down (last error: upstream (reset after 9h)) (reset after 30s)";
        let failure = provider_failure_from_result(
            &result(json!({"subtype": "success", "is_error": true, "api_error_status": 429, "result": text})),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            failure.reset_at,
            Some(Some("2026-01-01T00:00:30.000Z".to_owned()))
        );
    }

    #[test]
    fn error_subtypes_prefer_listed_errors_and_skip_diagnostics() {
        let failure = provider_failure_from_result(
            &result(json!({"subtype": "error_during_execution",
                "errors": ["[ede_diagnostic] noise", "Something broke"]})),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(failure.message, "Something broke");
        assert_eq!(failure.code.as_deref(), Some("error_during_execution"));
        let context = provider_failure_from_result(
            &result(json!({"subtype": "success", "terminal_reason": "prompt_too_long"})),
            at(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(context.message, CONTEXT_WINDOW_FULL_ERROR);
        assert_eq!(context.code.as_deref(), Some("prompt_too_long"));
    }

    #[test]
    fn foreign_results_are_recognized() {
        let echoed = result(json!({"subtype": "success", "user_message_uuids": ["a", "b"]}));
        assert!(!is_result_for_other_turn(
            &echoed,
            "b",
            &[],
            PromptEchoMode::Unknown
        ));
        assert!(is_result_for_other_turn(
            &echoed,
            "c",
            &[],
            PromptEchoMode::Unknown
        ));
        assert!(!is_result_for_other_turn(
            &echoed,
            "c",
            &["a".into()],
            PromptEchoMode::Unknown
        ));
        let task = result(json!({"subtype": "success", "origin": {"kind": "task-notification"}}));
        assert!(!is_result_for_other_turn(
            &task,
            "c",
            &[],
            PromptEchoMode::Unknown
        ));
        assert!(is_result_for_other_turn(
            &task,
            "c",
            &[],
            PromptEchoMode::Echoes
        ));
        assert!(is_empty_task_notification_success(&task));
        let missing = result(json!({"subtype": "error_during_execution",
            "errors": ["No conversation found with session ID: abc"]}));
        assert!(is_conversation_not_found(&missing));
    }

    #[test]
    fn versions_and_reset_times() {
        assert!(resume_restores_model_ledger(Some("2.1.280")));
        assert!(!resume_restores_model_ledger(Some("2.1.111")));
        assert!(!resume_restores_model_ledger(None));
        let rewritten = result(json!({"subtype": "success", "terminal_reason": "api_error",
            "result": "API Error: 400 Claude Code 2.0.1 does not support this model; version 2.1.0 or newer is required."}));
        assert_eq!(
            rewritten_version(&rewritten, Some("2.1.300")).as_deref(),
            Some("2.0.1")
        );
        assert_eq!(rewritten_version(&rewritten, Some("2.0.1")), None);
        assert_eq!(
            usage_limit_reset_at(Some(&json!(1_767_225_600))).as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(usage_limit_reset_at(Some(&json!("soon"))), None);
        assert_eq!(usage_limit_reset_at(Some(&json!(-5))), None);
    }

    #[test]
    fn api_retry_failures() {
        let retry = provider_failure_from_api_retry("rate_limit", Some(429.0));
        assert_eq!(retry.message, "Claude API rate limit.");
        assert_eq!(retry.class, OrchestrationV2ProviderFailureClass::UsageLimit);
        let offline = provider_failure_from_api_retry("connection_error", None);
        assert_eq!(
            offline.class,
            OrchestrationV2ProviderFailureClass::TransportError
        );
        assert_eq!(offline.code.as_deref(), Some("connection_error"));
    }
}
