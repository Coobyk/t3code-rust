//! The approvals and questions a thread is waiting on.

use serde_json::Value;

use super::pending_input::{Question, QuestionOption};
use crate::sync::projection::ThreadProjection;
use crate::sync::row::{self, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAlways,
    Decline,
    Cancel,
}

impl ApprovalDecision {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::AcceptForSession => "acceptForSession",
            Self::AcceptAlways => "acceptAlways",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    pub request_id: String,
    pub request_kind: String,
    pub detail: Option<String>,
    pub reason: Option<String>,
    pub app_name: Option<String>,
    /// False once the provider can no longer take an answer.
    pub live: bool,
    pub supports_feedback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUserInput {
    pub request_id: String,
    pub questions: Vec<Question>,
    pub response_capability: String,
    /// Answered by sending a message, so it can be dismissed instead.
    pub dismissible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingRequests {
    pub approvals: Vec<PendingApproval>,
    pub user_inputs: Vec<PendingUserInput>,
}

fn question(value: &Value) -> Option<Question> {
    let object = value.as_object()?;
    let text = |key: &str| row::str_field(object, key).map(str::to_owned);
    Some(Question {
        id: text("id")?,
        header: text("header").unwrap_or_default(),
        question: text("question").unwrap_or_default(),
        options: row::rows(object.get("options"))
            .iter()
            .map(|option| QuestionOption {
                label: row::str_field(option, "label").unwrap_or("").to_owned(),
                value: row::str_field(option, "value").map(str::to_owned),
            })
            .collect(),
        multi_select: row::bool_field(object, "multiSelect"),
        min_selections: row::u64_field(object, "minSelections").map(|count| count as usize),
        allow_custom_answer: object.get("allowCustomAnswer").and_then(Value::as_bool),
        initial_answer: text("initialAnswer"),
        required: object.get("required").and_then(Value::as_bool),
    })
}

fn latest_item<'a>(items: &'a [Row], kind: &str, request_id: &str) -> Option<&'a Row> {
    items.iter().rev().find(|item| {
        row::str_field(item, "type") == Some(kind)
            && row::str_field(item, "requestId") == Some(request_id)
    })
}

pub fn pending_requests(projection: &ThreadProjection) -> PendingRequests {
    let mut pending = PendingRequests::default();
    for request in &projection.runtime_requests {
        if row::str_field(request, "status") != Some("pending") {
            continue;
        }
        let request_id = row::id(request);
        let capability = request.get("responseCapability").and_then(Value::as_object);
        let capability_type = capability
            .and_then(|c| row::str_field(c, "type"))
            .unwrap_or("not_resumable");
        let kind = row::str_field(request, "kind").unwrap_or("");
        match kind {
            "user_input" => {
                let Some(item) =
                    latest_item(&projection.turn_items, "user_input_request", request_id)
                else {
                    continue;
                };
                pending.user_inputs.push(PendingUserInput {
                    request_id: request_id.to_owned(),
                    questions: item
                        .get("questions")
                        .and_then(Value::as_array)
                        .map(|questions| questions.iter().filter_map(question).collect())
                        .unwrap_or_default(),
                    response_capability: capability_type.to_owned(),
                    dismissible: row::str_field(item, "responseMode") == Some("message")
                        || capability_type == "message",
                });
            }
            "auth_refresh" | "dynamic_tool_call" => {}
            _ => {
                let item = latest_item(&projection.turn_items, "approval_request", request_id);
                let text = |key: &str| {
                    item.and_then(|item| row::str_field(item, key))
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                pending.approvals.push(PendingApproval {
                    request_id: request_id.to_owned(),
                    request_kind: kind.to_owned(),
                    detail: text("prompt"),
                    reason: text("reason"),
                    app_name: text("appName"),
                    live: capability_type == "live",
                    supports_feedback: capability_type == "live"
                        && capability.is_some_and(|c| row::bool_field(c, "supportsFeedback")),
                });
            }
        }
    }
    pending
}

/// The approvals a redirect must decline first: any one still pending would block the
/// agent. A request the provider can no longer answer has nothing to decline.
pub fn approvals_to_decline(approvals: &[PendingApproval]) -> Vec<&str> {
    approvals
        .iter()
        .filter(|a| a.live)
        .map(|a| a.request_id.as_str())
        .collect()
}

/// Feedback is a decline with a reason, and only a live request that supports it takes one.
pub fn feedback_response(
    approval: &PendingApproval,
    feedback: &str,
) -> Option<(ApprovalDecision, String)> {
    let feedback = feedback.trim();
    (approval.supports_feedback && approval.live && !feedback.is_empty())
        .then(|| (ApprovalDecision::Decline, feedback.to_owned()))
}

/// Makes characters that draw nothing visible, so approval text cannot hide what it runs.
pub fn escape_undrawn(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        let undrawn = (c.is_control() && c != '\n' && c != '\t')
            || matches!(c,
                '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}');
        if undrawn {
            escaped.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            escaped.push(c);
        }
    }
    escaped
}
