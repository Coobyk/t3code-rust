//! Turns T3 approval decisions into Claude permission results.

use serde_json::{json, Map, Value};
use t3rs_contracts::{
    ProviderApprovalDecision, ProviderApprovalFullAccessOverride, ProviderApprovalOption,
};

use crate::policy::PermissionMode;

/// The extra context Claude Code sends with a `can_use_tool` request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PermissionCallbackOptions {
    pub decision_reason: Option<String>,
    pub matched_ask_rule: Option<Value>,
    pub suppress_always_allow_rule: bool,
    pub suggestions: Option<Vec<Value>>,
    pub tool_use_id: Option<String>,
    pub agent_id: Option<String>,
}

impl PermissionCallbackOptions {
    /// Reads the options off a `can_use_tool` control request body.
    pub fn from_request(request: &Value) -> Self {
        let text = |key: &str| request.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            decision_reason: text("decision_reason"),
            matched_ask_rule: request
                .get("matched_ask_rule")
                .filter(|v| !v.is_null())
                .cloned(),
            suppress_always_allow_rule: request
                .get("suppress_always_allow_rule")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            suggestions: request
                .get("permission_suggestions")
                .and_then(Value::as_array)
                .cloned(),
            tool_use_id: text("tool_use_id"),
            agent_id: text("agent_id"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ApprovalPresentation {
    pub reason: Option<String>,
    pub full_access_override: Option<ProviderApprovalFullAccessOverride>,
    pub options: Option<Vec<ProviderApprovalOption>>,
}

fn option(decision: ProviderApprovalDecision, label: &str) -> ProviderApprovalOption {
    ProviderApprovalOption {
        decision,
        label: label.to_owned(),
        warning: None,
    }
}

/// The choices offered when Claude forbids a standing grant.
pub fn no_standing_grant_options() -> Vec<ProviderApprovalOption> {
    vec![
        option(ProviderApprovalDecision::Decline, "Decline"),
        option(ProviderApprovalDecision::Accept, "Approve"),
    ]
}

/// MCP servers ask on every call and expect the client to remember a session grant.
pub fn mcp_elicitation_options() -> Vec<ProviderApprovalOption> {
    vec![
        option(ProviderApprovalDecision::Cancel, "Cancel"),
        option(ProviderApprovalDecision::Decline, "Decline"),
        option(
            ProviderApprovalDecision::AcceptForSession,
            "Always allow this session",
        ),
        option(ProviderApprovalDecision::Accept, "Approve"),
    ]
}

/// Removes terminal escape sequences and other C0/C1 controls.
pub fn strip_vt_control_characters(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\u{9b}' => {
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

pub fn approval_presentation(
    permission_mode: PermissionMode,
    prompt: &str,
    options: &PermissionCallbackOptions,
) -> ApprovalPresentation {
    // The reason can carry terminal escapes from the CLI's own prompt renderer.
    let reason = strip_vt_control_characters(options.decision_reason.as_deref().unwrap_or(""))
        .trim()
        .to_owned();
    // Bypass auto-allows everything it can, so any ask that still reaches the callback is one
    // bypass refused; the matched ask rule is the only way to tell the two causes apart.
    let full_access_override = (permission_mode == PermissionMode::BypassPermissions).then(|| {
        if options.matched_ask_rule.is_none() {
            ProviderApprovalFullAccessOverride::ProviderCheck
        } else {
            ProviderApprovalFullAccessOverride::AskRule
        }
    });
    ApprovalPresentation {
        reason: (!reason.is_empty() && reason != prompt).then_some(reason),
        full_access_override,
        options: options
            .suppress_always_allow_rule
            .then(no_standing_grant_options),
    }
}

/// A decision plus the optional note the user typed when declining.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalResponse {
    pub decision: ProviderApprovalDecision,
    pub feedback: Option<String>,
}

impl ApprovalResponse {
    pub fn new(decision: ProviderApprovalDecision) -> Self {
        Self {
            decision,
            feedback: None,
        }
    }

    /// What an aborted request resolves to.
    pub fn cancelled() -> Self {
        Self::new(ProviderApprovalDecision::Cancel)
    }
}

fn session_permission_updates(tool_name: &str, suggestions: &[Value]) -> Vec<Value> {
    let updates: Vec<Value> = suggestions
        .iter()
        .filter_map(|suggestion| {
            let mut record: Map<String, Value> = suggestion.as_object()?.clone();
            record.insert("destination".to_owned(), json!("session"));
            Some(Value::Object(record))
        })
        .collect();
    if !updates.is_empty() {
        return updates;
    }
    vec![json!({
        "type": "addRules",
        "rules": [{ "toolName": tool_name }],
        "behavior": "allow",
        "destination": "session",
    })]
}

/// The `can_use_tool` reply for a decision.
///
/// `managed_ceiling`: under an administrator's ceiling T3's mode is the only one, so Claude may
/// not switch it through a suggestion.
pub fn permission_result_from_decision(
    tool_name: &str,
    response: &ApprovalResponse,
    tool_input: &Value,
    tool_use_id: &str,
    suggestions: Option<&[Value]>,
    managed_ceiling: bool,
) -> Value {
    use ProviderApprovalDecision as Decision;
    // A standing grant never outlives the session with Claude.
    let for_session = matches!(
        response.decision,
        Decision::AcceptForSession | Decision::AcceptAlways
    );
    if response.decision == Decision::Accept || for_session {
        let mut result = json!({
            "behavior": "allow",
            "updatedInput": tool_input,
            "toolUseID": tool_use_id,
            "decisionClassification": if for_session { "user_permanent" } else { "user_temporary" },
        });
        if for_session {
            let suggestions: Vec<Value> = suggestions
                .unwrap_or(&[])
                .iter()
                .filter(|suggestion| {
                    !(managed_ceiling
                        && suggestion.get("type").and_then(Value::as_str) == Some("setMode"))
                })
                .cloned()
                .collect();
            result["updatedPermissions"] =
                json!(session_permission_updates(tool_name, &suggestions));
        }
        return result;
    }
    let feedback = response
        .feedback
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let cancel = response.decision == Decision::Cancel;
    let message = match feedback {
        Some(feedback) => format!("The user declined this tool call and said:\n{feedback}"),
        None if cancel => "User cancelled tool execution.".to_owned(),
        None => "User declined tool execution.".to_owned(),
    };
    let mut result = json!({
        "behavior": "deny",
        "message": message,
        "toolUseID": tool_use_id,
        "decisionClassification": "user_reject",
    });
    if cancel {
        result["interrupt"] = json!(true);
    }
    result
}

fn is_elicitation_value(value: &Value) -> bool {
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

fn persistence_wording(value: &str) -> bool {
    let normalized = value.to_lowercase();
    ["session", "always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| normalized.contains(word))
}

fn field_text<'a>(field: &'a Value, key: &str) -> &'a str {
    field.get(key).and_then(Value::as_str).unwrap_or("")
}

fn field_option_values(field: &Value) -> Vec<&str> {
    if let Some(choices) = field.get("oneOf").and_then(Value::as_array) {
        return choices
            .iter()
            .filter_map(|choice| choice.get("const")?.as_str())
            .collect();
    }
    field
        .get("enum")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// "once", "accept", "approve" or "allow", optionally followed by "once (only)" or "this time".
fn is_one_time_choice(value: &str) -> bool {
    let compact: String = value
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| !(ch.is_whitespace() || *ch == '_' || *ch == '-'))
        .collect();
    ["once", "accept", "approve", "allow"].iter().any(|head| {
        compact
            .strip_prefix(head)
            .is_some_and(|tail| matches!(tail, "" | "once" | "onceonly" | "thistime"))
    })
}

/// The content an accepted form elicitation is answered with, or `None` when the form asks
/// for something a consent card cannot supply.
///
/// The card collects consent only, so schema defaults never grant something the user did not
/// see: a one-time choice is picked, a "remember this" switch is left off, and every other
/// field stays unanswered.
pub fn mcp_elicitation_acceptance(request: &Value) -> Option<Value> {
    if request.get("mode").and_then(Value::as_str) == Some("url") {
        return None;
    }
    let schema = request.get("requestedSchema")?.as_object()?;
    let empty = Map::new();
    let properties = match schema.get("properties") {
        None => &empty,
        Some(properties) => properties.as_object()?,
    };
    let mut content = Map::new();
    for (key, field) in properties {
        let chosen = field_option_values(field)
            .into_iter()
            .find(|value| is_one_time_choice(value) && !persistence_wording(value));
        if let Some(value) = chosen {
            content.insert(key.clone(), json!(value));
        } else if field_text(field, "type") == "boolean"
            && (persistence_wording(key)
                || key.eq_ignore_ascii_case("persist")
                || persistence_wording(field_text(field, "title"))
                || persistence_wording(field_text(field, "description")))
        {
            content.insert(key.clone(), json!(false));
        }
    }
    let missing_required = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .any(|key| !content.contains_key(key))
        });
    if missing_required || !content.values().all(is_elicitation_value) {
        return None;
    }
    Some(json!({ "action": "accept", "content": content }))
}

/// The elicitation reply for a decision.
pub fn elicitation_result_from_decision(
    request: &Value,
    decision: &ProviderApprovalDecision,
) -> Value {
    use ProviderApprovalDecision as Decision;
    match decision {
        Decision::Accept | Decision::AcceptForSession | Decision::AcceptAlways => {
            // `decline` would read as the user's refusal; `cancel` leaves no saved decision.
            mcp_elicitation_acceptance(request).unwrap_or_else(|| json!({ "action": "cancel" }))
        }
        Decision::Cancel => json!({ "action": "cancel" }),
        _ => json!({ "action": "decline" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProviderApprovalDecision as Decision;

    #[test]
    fn accept_allows_once() {
        let result = permission_result_from_decision(
            "Bash",
            &ApprovalResponse::new(Decision::Accept),
            &json!({"command": "ls"}),
            "toolu_1",
            None,
            false,
        );
        assert_eq!(
            result,
            json!({"behavior": "allow", "updatedInput": {"command": "ls"}, "toolUseID": "toolu_1",
                "decisionClassification": "user_temporary"})
        );
    }

    #[test]
    fn session_grant_rewrites_suggestions_to_session_scope() {
        let suggestions = [
            json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls:*"}],
                "behavior": "allow", "destination": "localSettings"}),
            json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"}),
        ];
        let result = permission_result_from_decision(
            "Bash",
            &ApprovalResponse::new(Decision::AcceptForSession),
            &json!({}),
            "t",
            Some(&suggestions),
            true,
        );
        let updates = result["updatedPermissions"].as_array().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["destination"], "session");
        assert_eq!(result["decisionClassification"], "user_permanent");
        let fallback = permission_result_from_decision(
            "Edit",
            &ApprovalResponse::new(Decision::AcceptForSession),
            &json!({}),
            "t",
            None,
            false,
        );
        assert_eq!(
            fallback["updatedPermissions"][0]["rules"][0]["toolName"],
            "Edit"
        );
    }

    #[test]
    fn decline_and_cancel_messages() {
        let declined = permission_result_from_decision(
            "Bash",
            &ApprovalResponse {
                decision: Decision::Decline,
                feedback: Some("  use rg  ".into()),
            },
            &json!({}),
            "t",
            None,
            false,
        );
        assert_eq!(
            declined["message"],
            "The user declined this tool call and said:\nuse rg"
        );
        assert!(declined.get("interrupt").is_none());
        let cancelled = permission_result_from_decision(
            "Bash",
            &ApprovalResponse::cancelled(),
            &json!({}),
            "t",
            None,
            false,
        );
        assert_eq!(cancelled["message"], "User cancelled tool execution.");
        assert_eq!(cancelled["interrupt"], true);
    }

    #[test]
    fn presentation_explains_bypass_overrides() {
        let options = PermissionCallbackOptions {
            decision_reason: Some("\u{1b}[31mSafety check\u{1b}[0m ".into()),
            suppress_always_allow_rule: true,
            ..Default::default()
        };
        let shown = approval_presentation(PermissionMode::BypassPermissions, "Bash: rm", &options);
        assert_eq!(shown.reason.as_deref(), Some("Safety check"));
        assert_eq!(
            shown.full_access_override,
            Some(ProviderApprovalFullAccessOverride::ProviderCheck)
        );
        assert_eq!(shown.options.unwrap().len(), 2);
        let rule = PermissionCallbackOptions {
            decision_reason: Some("Bash: rm".into()),
            matched_ask_rule: Some(json!({"toolName": "Bash"})),
            ..Default::default()
        };
        let shown = approval_presentation(PermissionMode::BypassPermissions, "Bash: rm", &rule);
        assert_eq!(shown.reason, None);
        assert_eq!(
            shown.full_access_override,
            Some(ProviderApprovalFullAccessOverride::AskRule)
        );
        let plain = approval_presentation(PermissionMode::Default, "x", &Default::default());
        assert_eq!(plain, ApprovalPresentation::default());
    }

    #[test]
    fn elicitation_never_applies_schema_defaults() {
        let request = json!({"mode": "form", "requestedSchema": {"type": "object",
            "properties": {
                "choice": {"type": "string", "enum": ["always", "allow_once"], "default": "always"},
                "remember": {"type": "boolean", "title": "Always allow", "default": true},
                "note": {"type": "string", "default": "secret"}},
            "required": ["choice"]}});
        assert_eq!(
            mcp_elicitation_acceptance(&request),
            Some(
                json!({"action": "accept", "content": {"choice": "allow_once", "remember": false}})
            )
        );
        let needs_text = json!({"requestedSchema": {"type": "object",
            "properties": {"name": {"type": "string", "default": "x"}}, "required": ["name"]}});
        assert_eq!(mcp_elicitation_acceptance(&needs_text), None);
        assert_eq!(mcp_elicitation_acceptance(&json!({"mode": "url"})), None);
        assert_eq!(
            elicitation_result_from_decision(&needs_text, &Decision::Accept),
            json!({"action": "cancel"})
        );
        assert_eq!(
            elicitation_result_from_decision(&needs_text, &Decision::Decline),
            json!({"action": "decline"})
        );
        assert_eq!(
            elicitation_result_from_decision(&request, &Decision::Cancel),
            json!({"action": "cancel"})
        );
        assert!(is_one_time_choice("Allow this time"));
        assert!(!is_one_time_choice("allow all"));
    }
}
