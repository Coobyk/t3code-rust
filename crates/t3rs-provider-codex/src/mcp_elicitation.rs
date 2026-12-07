//! Maps MCP elicitation requests to approval options and back to responses.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use t3rs_contracts::{ProviderApprovalDecision, ProviderApprovalOption};

use crate::schema::{McpServerElicitationRequestParams, McpServerElicitationRequestResponse};

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Persist {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Default, Deserialize)]
struct NamedTarget {
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    app_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Metadata {
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    app_name: Option<String>,
    #[serde(default, rename = "appName")]
    app_name_camel: Option<String>,
    #[serde(default)]
    connector_name: Option<String>,
    #[serde(default, rename = "connectorName")]
    connector_name_camel: Option<String>,
    #[serde(default, rename = "allowPersistentApproval")]
    allow_persistent_approval: Option<bool>,
    #[serde(default)]
    persist: Option<Persist>,
    #[serde(default)]
    target: Option<NamedTarget>,
    #[serde(default)]
    tool_params: Option<NamedTarget>,
}

#[derive(Debug, Deserialize)]
struct OneOfOption {
    r#const: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FormField {
    #[serde(default)]
    r#type: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    default: Option<Value>,
    #[serde(default)]
    r#enum: Option<Vec<String>>,
    #[serde(default, rename = "enumNames")]
    enum_names: Option<Vec<String>>,
    #[serde(default, rename = "oneOf")]
    one_of: Option<Vec<OneOfOption>>,
}

#[derive(Debug, Default, Deserialize)]
struct Form {
    #[serde(default)]
    properties: Option<Map<String, Value>>,
    #[serde(default)]
    required: Option<Vec<String>>,
}

struct FieldOption {
    value: String,
    label: Option<String>,
}

fn persistence_decision(value: &str) -> Option<ProviderApprovalDecision> {
    let normalized = value.to_lowercase();
    if normalized.contains("session") {
        return Some(ProviderApprovalDecision::AcceptForSession);
    }
    ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| normalized.contains(word))
        .then_some(ProviderApprovalDecision::AcceptAlways)
}

/// The form's fields, or `None` when the request has no usable form.
fn form_fields(
    mode: &str,
    requested_schema: Option<&Value>,
) -> Option<(Vec<(String, FormField)>, Vec<String>)> {
    if mode == "url" {
        return None;
    }
    let form: Form = serde_json::from_value(requested_schema?.clone()).ok()?;
    let mut fields = Vec::new();
    for (key, value) in form.properties.unwrap_or_default() {
        fields.push((key, serde_json::from_value(value).ok()?));
    }
    Some((fields, form.required.unwrap_or_default()))
}

fn field_options(field: &FormField) -> Vec<FieldOption> {
    if let Some(one_of) = &field.one_of {
        return one_of
            .iter()
            .map(|option| FieldOption {
                value: option.r#const.clone(),
                label: option.title.clone(),
            })
            .collect();
    }
    field
        .r#enum
        .iter()
        .flatten()
        .enumerate()
        .map(|(index, value)| FieldOption {
            value: value.clone(),
            label: field
                .enum_names
                .as_ref()
                .and_then(|names| names.get(index).cloned()),
        })
        .collect()
}

fn is_persistence_field(key: &str, field: &FormField) -> bool {
    persistence_decision(key).is_some()
        || key.eq_ignore_ascii_case("persist")
        || persistence_decision(field.title.as_deref().unwrap_or("")).is_some()
        || persistence_decision(field.description.as_deref().unwrap_or("")).is_some()
}

static ALLOW_APP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^Allow ChatGPT to use (.+?)\?$").expect("valid regex"));
static ACCEPT_ONCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:once|accept|approve|allow)(?:[_\s-]*(?:once(?:[_\s-]*only)?|this[_\s-]*time))?$",
    )
    .expect("valid regex")
});

#[derive(Debug, Clone, PartialEq)]
pub struct McpElicitationDescription {
    pub app_name: String,
    pub options: Vec<ProviderApprovalOption>,
}

fn option(decision: ProviderApprovalDecision, label: &str) -> ProviderApprovalOption {
    ProviderApprovalOption {
        decision,
        label: label.to_owned(),
        warning: None,
    }
}

pub fn describe_mcp_elicitation(
    payload: &McpServerElicitationRequestParams,
) -> McpElicitationDescription {
    let metadata: Option<Metadata> = payload
        .meta
        .as_ref()
        .filter(|meta| meta.is_object())
        .and_then(|meta| serde_json::from_value(meta.clone()).ok());
    let metadata_ref = metadata.as_ref();
    let target = metadata_ref.and_then(|m| m.target.as_ref());
    let tool_params = metadata_ref.and_then(|m| m.tool_params.as_ref());
    let app_name = metadata_ref
        .and_then(|m| m.app_name.clone())
        .or_else(|| metadata_ref.and_then(|m| m.app_name_camel.clone()))
        .or_else(|| metadata_ref.and_then(|m| m.app.clone()))
        .or_else(|| target.and_then(|t| t.app.clone()))
        .or_else(|| target.and_then(|t| t.name.clone()))
        .or_else(|| tool_params.and_then(|t| t.app_name.clone()))
        .or_else(|| tool_params.and_then(|t| t.app.clone()))
        .or_else(|| {
            ALLOW_APP
                .captures(&payload.message)
                .map(|captures| captures[1].to_owned())
        })
        .or_else(|| metadata_ref.and_then(|m| m.connector_name.clone()))
        .or_else(|| metadata_ref.and_then(|m| m.connector_name_camel.clone()))
        .unwrap_or_else(|| payload.server_name.clone());

    let mut session_label: Option<String> = None;
    let mut always_label: Option<String> = None;
    let mut set = |decision: ProviderApprovalDecision, label: String| match decision {
        ProviderApprovalDecision::AcceptForSession => session_label = Some(label),
        _ => always_label = Some(label),
    };
    let persist_values = match metadata_ref.and_then(|m| m.persist.as_ref()) {
        Some(Persist::One(value)) => vec![value.clone()],
        Some(Persist::Many(values)) => values.clone(),
        None => Vec::new(),
    };
    for value in persist_values {
        if let Some(decision) = persistence_decision(&value) {
            set(decision, String::new());
        }
    }
    if metadata_ref.and_then(|m| m.allow_persistent_approval) == Some(true) {
        set(ProviderApprovalDecision::AcceptAlways, String::new());
    }
    let form = form_fields(&payload.mode, payload.requested_schema.as_ref());
    for (key, field) in form.iter().flat_map(|(fields, _)| fields) {
        for candidate in field_options(field) {
            if let Some(decision) = persistence_decision(&candidate.value) {
                set(decision, candidate.label.unwrap_or_default());
            }
        }
        if field.r#type.as_deref() == Some("boolean") && is_persistence_field(key, field) {
            set(
                ProviderApprovalDecision::AcceptAlways,
                field.title.clone().unwrap_or_default(),
            );
        }
    }

    let accepts = |decision| {
        to_mcp_elicitation_response(&payload.mode, payload.requested_schema.as_ref(), decision)
            .action
            == "accept"
    };
    let mut options = vec![
        option(ProviderApprovalDecision::Cancel, "Cancel"),
        option(ProviderApprovalDecision::Decline, "Decline"),
    ];
    if let Some(label) =
        session_label.filter(|_| accepts(ProviderApprovalDecision::AcceptForSession))
    {
        let label = if label.is_empty() {
            "Always allow this session"
        } else {
            &label
        };
        options.push(option(ProviderApprovalDecision::AcceptForSession, label));
    }
    if let Some(label) = always_label.filter(|_| accepts(ProviderApprovalDecision::AcceptAlways)) {
        let label = if label.is_empty() {
            "Always allow"
        } else {
            &label
        };
        options.push(option(ProviderApprovalDecision::AcceptAlways, label));
    }
    options.push(option(ProviderApprovalDecision::Accept, "Approve"));
    McpElicitationDescription { app_name, options }
}

fn action(action: &str) -> McpServerElicitationRequestResponse {
    McpServerElicitationRequestResponse {
        action: action.to_owned(),
        meta: None,
        content: None,
    }
}

pub fn to_mcp_elicitation_response(
    mode: &str,
    requested_schema: Option<&Value>,
    decision: ProviderApprovalDecision,
) -> McpServerElicitationRequestResponse {
    match decision {
        ProviderApprovalDecision::Decline => return action("decline"),
        ProviderApprovalDecision::Cancel => return action("cancel"),
        _ => {}
    }
    // T3 cannot answer these itself. `decline` reads as the user's refusal, and Codex's browser
    // plugin saves it as a thread-wide site denial; `cancel` leaves no saved decision.
    if mode == "url" {
        return action("cancel");
    }
    let persist = match decision {
        ProviderApprovalDecision::AcceptForSession => Some("session"),
        ProviderApprovalDecision::AcceptAlways => Some("always"),
        _ => None,
    };
    let form = form_fields(mode, requested_schema);
    let mut content = Map::new();
    for (key, field) in form.iter().flat_map(|(fields, _)| fields) {
        let chosen = field_options(field).into_iter().find(|candidate| {
            if persist.is_some() {
                persistence_decision(&candidate.value).as_ref() == Some(&decision)
            } else {
                ACCEPT_ONCE.is_match(candidate.value.trim())
                    && persistence_decision(&candidate.value).is_none()
            }
        });
        if let Some(chosen) = chosen {
            content.insert(key.clone(), Value::String(chosen.value));
        } else if field.r#type.as_deref() == Some("boolean") && is_persistence_field(key, field) {
            content.insert(
                key.clone(),
                Value::Bool(decision == ProviderApprovalDecision::AcceptAlways),
            );
        } else if let Some(default) = field.default.as_ref().filter(|value| !value.is_null()) {
            content.insert(key.clone(), default.clone());
        }
    }
    if let Some((_, required)) = &form {
        if required.iter().any(|key| !content.contains_key(key)) {
            return action("cancel");
        }
    }
    McpServerElicitationRequestResponse {
        action: "accept".to_owned(),
        meta: persist.map(|persist| serde_json::json!({ "persist": persist })),
        content: form.is_some().then_some(Value::Object(content)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(meta: Value, schema: Value, mode: &str) -> McpServerElicitationRequestParams {
        McpServerElicitationRequestParams {
            server_name: "codex_apps".into(),
            thread_id: "t".into(),
            turn_id: None,
            meta: (!meta.is_null()).then_some(meta),
            message: "Allow ChatGPT to use Linear?".into(),
            mode: mode.into(),
            requested_schema: (!schema.is_null()).then_some(schema),
            elicitation_id: None,
            url: None,
        }
    }

    fn decisions(description: &McpElicitationDescription) -> Vec<&str> {
        description
            .options
            .iter()
            .map(|option| option.decision.as_str())
            .collect()
    }

    #[test]
    fn names_app_and_offers_persistence_from_metadata() {
        let described = describe_mcp_elicitation(&request(
            json!({"persist": ["session", "always"], "connector_name": "Conn"}),
            Value::Null,
            "form",
        ));
        assert_eq!(described.app_name, "Linear");
        assert_eq!(
            decisions(&described),
            [
                "cancel",
                "decline",
                "acceptForSession",
                "acceptAlways",
                "accept"
            ]
        );
        assert_eq!(described.options[2].label, "Always allow this session");

        let fallback = McpServerElicitationRequestParams {
            message: "Proceed?".into(),
            ..request(Value::Null, Value::Null, "form")
        };
        assert_eq!(describe_mcp_elicitation(&fallback).app_name, "codex_apps");
    }

    #[test]
    fn answers_enum_forms() {
        let schema = json!({
            "properties": {"approval": {
                "type": "string",
                "oneOf": [
                    {"const": "allow_once", "title": "Once"},
                    {"const": "allow_session", "title": "This chat"},
                    {"const": "allow_always", "title": "Forever"}
                ]
            }},
            "required": ["approval"]
        });
        let payload = request(Value::Null, schema.clone(), "form");
        let described = describe_mcp_elicitation(&payload);
        assert_eq!(
            decisions(&described),
            [
                "cancel",
                "decline",
                "acceptForSession",
                "acceptAlways",
                "accept"
            ]
        );
        assert_eq!(described.options[2].label, "This chat");
        let once =
            to_mcp_elicitation_response("form", Some(&schema), ProviderApprovalDecision::Accept);
        assert_eq!(once.content, Some(json!({"approval": "allow_once"})));
        assert_eq!(once.meta, None);
        let always = to_mcp_elicitation_response(
            "form",
            Some(&schema),
            ProviderApprovalDecision::AcceptAlways,
        );
        assert_eq!(always.content, Some(json!({"approval": "allow_always"})));
        assert_eq!(always.meta, Some(json!({"persist": "always"})));
    }

    #[test]
    fn boolean_persistence_defaults_and_missing_required() {
        let schema = json!({
            "properties": {
                "remember": {"type": "boolean", "title": "Always allow this tool"},
                "note": {"type": "string", "default": "ok"}
            },
            "required": ["remember", "note"]
        });
        let accept =
            to_mcp_elicitation_response("form", Some(&schema), ProviderApprovalDecision::Accept);
        assert_eq!(
            accept.content,
            Some(json!({"remember": false, "note": "ok"}))
        );
        let described = describe_mcp_elicitation(&request(Value::Null, schema, "form"));
        assert_eq!(described.options[2].label, "Always allow this tool");

        let unanswerable =
            json!({"properties": {"name": {"type": "string"}}, "required": ["name"]});
        assert_eq!(
            to_mcp_elicitation_response(
                "form",
                Some(&unanswerable),
                ProviderApprovalDecision::Accept
            )
            .action,
            "cancel"
        );
    }

    #[test]
    fn url_mode_cancels_instead_of_accepting() {
        assert_eq!(
            to_mcp_elicitation_response("url", None, ProviderApprovalDecision::Accept).action,
            "cancel"
        );
        assert_eq!(
            to_mcp_elicitation_response("url", None, ProviderApprovalDecision::Decline).action,
            "decline"
        );
        let no_form =
            to_mcp_elicitation_response("form", None, ProviderApprovalDecision::AcceptForSession);
        assert_eq!(no_form.action, "accept");
        assert_eq!(no_form.content, None);
        assert_eq!(no_form.meta, Some(json!({"persist": "session"})));
    }
}
