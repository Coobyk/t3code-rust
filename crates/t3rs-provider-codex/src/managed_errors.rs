//! Curated messages for structured failures of ChatGPT-managed Codex access.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedError {
    pub code: &'static str,
    pub message: &'static str,
    /// The failure is an exhausted allowance rather than a provider error.
    pub usage_limit: bool,
}

const NOT_ELIGIBLE: &str = "ChatGPT sharing is unavailable for this account or workspace. Use another provider or check its sharing policy.";
const ROUTE_NOT_SUPPORTED: &str = "ChatGPT does not support this request route.";
const INVALID_USER: &str = "ChatGPT could not validate this connection. Check the selected account and sharing permissions.";
const USER_UNAVAILABLE: &str = "ChatGPT is temporarily unavailable. Try again shortly.";
const SHARING_USAGE_LIMIT: &str = "subscription_sharing_usage_limit_exceeded";
const UNSUPPORTED_CAPABILITY: &str = "subscription_sharing_unsupported_capability";

const FAILURES: &[(&str, &str)] = &[
    (
        "invalid_encrypted_content",
        "Codex could not verify this session's encrypted conversation history. Send another message to continue in a fresh session with the visible conversation history.",
    ),
    ("subscription_sharing_v2_user_not_eligible", NOT_ELIGIBLE),
    (
        SHARING_USAGE_LIMIT,
        "Your ChatGPT usage limit was reached. Check ChatGPT Usage settings for your available allowance.",
    ),
    (
        "subscription_sharing_workplace_individual_usage_limit_exceeded",
        "You reached your workspace's limit for using ChatGPT in other apps. Ask your workspace admin to increase it.",
    ),
    (
        "subscription_sharing_usage_unavailable",
        "ChatGPT usage is temporarily unavailable. Try again shortly.",
    ),
    (
        UNSUPPORTED_CAPABILITY,
        "Codex used a feature that ChatGPT sharing does not support. Use another provider for this request.",
    ),
    (
        "subscription_sharing_v2_client_not_enabled",
        "This app is not enabled for this ChatGPT connection. Use your existing CLI or another provider.",
    ),
    ("subscription_sharing_v2_route_not_supported", ROUTE_NOT_SUPPORTED),
    ("subscription_sharing_v2_invalid_user", INVALID_USER),
    ("subscription_sharing_v2_user_unavailable", USER_UNAVAILABLE),
    ("subscription_sharing_user_not_eligible", NOT_ELIGIBLE),
    ("subscription_sharing_route_not_supported", ROUTE_NOT_SUPPORTED),
    ("subscription_sharing_invalid_user", INVALID_USER),
    ("subscription_sharing_user_unavailable", USER_UNAVAILABLE),
    (
        "chatpass_v2_scope_not_authorized",
        "This ChatGPT grant does not authorize the request. Check the connection's sharing permissions.",
    ),
    (
        "chatpass_v2_invalid_authorization_context",
        "ChatGPT could not authorize this connection. Check the client and sharing permissions.",
    ),
];

const USAGE_LIMIT_CODES: &[&str] = &[
    SHARING_USAGE_LIMIT,
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
];

fn unwrap_error(value: &Value) -> Value {
    let parsed = match value {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => parsed,
            Err(_) => return value.clone(),
        },
        other => other.clone(),
    };
    match parsed.get("error") {
        Some(error) if parsed.is_object() => error.clone(),
        _ => parsed,
    }
}

fn managed_entry(code: &str) -> Option<(&'static str, &'static str)> {
    FAILURES.iter().copied().find(|(known, _)| *known == code)
}

fn sharing_code(value: &Value) -> Option<(&'static str, &'static str)> {
    let error = unwrap_error(value);
    let code = match &error {
        Value::Object(object) if object.contains_key("code") => object.get("code")?,
        other => other,
    };
    managed_entry(code.as_str()?)
}

/// Recognises a managed failure in a Codex error payload, a bare code, or
/// error text that embeds the service's JSON error.
pub fn classify_codex_managed_error(value: &Value) -> Option<ManagedError> {
    let error = unwrap_error(value);
    let messages: Vec<&str> = match &error {
        Value::String(text) => vec![text.as_str()],
        Value::Object(object) => ["message", "additionalDetails"]
            .into_iter()
            .filter_map(|key| object.get(key).and_then(Value::as_str))
            .collect(),
        _ => Vec::new(),
    };
    let (code, message) = sharing_code(&error)
        .or_else(|| {
            messages
                .iter()
                .find_map(|message| sharing_code(&Value::String((*message).to_owned())))
        })
        .or_else(|| {
            // Codex can stream ChatGPT's sharing-limit prose without its code.
            messages
                .iter()
                .any(|message| {
                    message.contains("has reached their Subscription Sharing usage limit")
                })
                .then(|| managed_entry(SHARING_USAGE_LIMIT))
                .flatten()
        })?;
    let mut failure = ManagedError {
        code,
        message,
        usage_limit: USAGE_LIMIT_CODES.contains(&code),
    };
    if code == UNSUPPORTED_CAPABILITY {
        let text = messages.join(" ");
        if text.contains("tool 'namespace'") {
            failure.message = "Codex sent a tool namespace that ChatGPT sharing does not support. Use another provider for this request.";
        } else if text.contains("additional_tools") {
            failure.message = "Codex sent an input item that ChatGPT sharing does not support. Use another provider for this request.";
        }
    }
    Some(failure)
}

/// [`classify_codex_managed_error`] for a bare code string.
pub fn classify_codex_managed_code(code: Option<&str>) -> Option<ManagedError> {
    classify_codex_managed_error(&Value::String(code?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_codes_in_every_carrier() {
        let bare =
            classify_codex_managed_error(&json!("chatpass_v2_scope_not_authorized")).unwrap();
        assert_eq!(bare.code, "chatpass_v2_scope_not_authorized");
        assert!(!bare.usage_limit);

        let nested = classify_codex_managed_error(&json!({
            "error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "x"}
        }))
        .unwrap();
        assert!(nested.usage_limit);

        let embedded = classify_codex_managed_error(&json!({
            "message": "{\"error\":{\"code\":\"subscription_sharing_invalid_user\"}}"
        }))
        .unwrap();
        assert_eq!(embedded.message, INVALID_USER);

        let prose = classify_codex_managed_error(&json!({
            "message": "generic",
            "additionalDetails": "The owner has reached their Subscription Sharing usage limit."
        }))
        .unwrap();
        assert_eq!(prose.code, SHARING_USAGE_LIMIT);
        assert!(prose.usage_limit);

        assert!(classify_codex_managed_error(&json!({"message": "plain failure"})).is_none());
        assert!(classify_codex_managed_error(&json!(42)).is_none());
    }

    #[test]
    fn unsupported_capability_names_the_feature() {
        let namespace = classify_codex_managed_error(&json!({
            "code": "subscription_sharing_unsupported_capability",
            "message": "unsupported tool 'namespace' in request"
        }))
        .unwrap();
        assert!(namespace.message.starts_with("Codex sent a tool namespace"));
        let input = classify_codex_managed_error(&json!({
            "code": "subscription_sharing_unsupported_capability",
            "message": "additional_tools not allowed"
        }))
        .unwrap();
        assert!(input.message.starts_with("Codex sent an input item"));
    }
}
