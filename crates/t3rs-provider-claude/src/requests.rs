//! Runtime requests: the approvals, questions and elicitations Claude waits on the user for.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use t3rs_contracts::ProviderApprovalDecision;
use tokio::sync::{mpsc, oneshot};

use crate::approval::{
    approval_presentation, elicitation_result_from_decision, mcp_elicitation_options,
    permission_result_from_decision, ApprovalResponse, PermissionCallbackOptions,
};
use crate::error::ClaudeError;
use crate::events::{ClaudeEvent, RuntimeRequestBody, RuntimeRequestStatus};
use crate::plan::{proposed_plan, user_input_answers, user_input_questions};
use crate::policy::PermissionMode;
use crate::query::ControlHandler;
use crate::time::{format_iso, Clock};
use crate::tools::{classify_native_tool, summarize_tool_request};

/// The user's answer to a runtime request.
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeResponse {
    Approval(ApprovalResponse),
    /// Answers to an `AskUserQuestion`, keyed by question text.
    Answers(Map<String, Value>),
}

struct Pending {
    provider_turn_id: Option<String>,
    reply: oneshot::Sender<RuntimeResponse>,
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Pending>,
    active_turn: Option<String>,
    permission_mode: Option<PermissionMode>,
    managed_ceiling: bool,
    next_id: u64,
}

/// Shared between the session and the query's control handler.
pub struct RuntimeRequests {
    events: mpsc::UnboundedSender<ClaudeEvent>,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl RuntimeRequests {
    pub fn new(events: mpsc::UnboundedSender<ClaudeEvent>, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            events,
            clock,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_turn(&self, provider_turn_id: Option<&str>) {
        self.state().active_turn = provider_turn_id.map(str::to_owned);
    }

    pub fn set_policy(&self, permission_mode: PermissionMode, managed_ceiling: bool) {
        let mut state = self.state();
        state.permission_mode = Some(permission_mode);
        state.managed_ceiling = managed_ceiling;
    }

    fn emit(
        &self,
        request_id: &str,
        turn: Option<String>,
        status: RuntimeRequestStatus,
        body: Option<RuntimeRequestBody>,
        decision: Option<ProviderApprovalDecision>,
    ) {
        let _ = self.events.send(ClaudeEvent::RuntimeRequestUpdated {
            request_id: request_id.to_owned(),
            provider_turn_id: turn,
            status,
            body,
            decision,
            occurred_at: format_iso(self.clock.now()),
        });
    }

    /// Delivers the user's answer. Fails when the request already settled.
    pub fn respond(&self, request_id: &str, response: RuntimeResponse) -> Result<(), ClaudeError> {
        let pending = self
            .state()
            .pending
            .remove(request_id)
            .ok_or(ClaudeError::RuntimeRequestNotPending)?;
        let decision = match &response {
            RuntimeResponse::Approval(approval) => Some(approval.decision.clone()),
            RuntimeResponse::Answers(_) => None,
        };
        self.emit(
            request_id,
            pending.provider_turn_id,
            RuntimeRequestStatus::Resolved,
            None,
            decision,
        );
        // The asker may have been withdrawn in the same instant; the answer is then moot.
        let _ = pending.reply.send(response);
        Ok(())
    }

    /// Cancels every pending request; Claude is told each was cancelled.
    pub fn cancel_all(&self) {
        let drained: Vec<(String, Pending)> = self.state().pending.drain().collect();
        for (request_id, pending) in drained {
            self.emit(
                &request_id,
                pending.provider_turn_id,
                RuntimeRequestStatus::Cancelled,
                None,
                None,
            );
        }
    }

    pub fn pending_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.state().pending.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Opens a request and waits for its answer; `None` when it was cancelled.
    async fn ask(self: &Arc<Self>, body: RuntimeRequestBody) -> Option<RuntimeResponse> {
        let (reply, answer) = oneshot::channel();
        let (request_id, turn) = {
            let mut state = self.state();
            state.next_id += 1;
            let request_id = format!("claude-request-{}", state.next_id);
            let turn = state.active_turn.clone();
            state.pending.insert(
                request_id.clone(),
                Pending {
                    provider_turn_id: turn.clone(),
                    reply,
                },
            );
            (request_id, turn)
        };
        self.emit(
            &request_id,
            turn,
            RuntimeRequestStatus::Pending,
            Some(body),
            None,
        );
        // Claude withdrawing the request drops this future while it is still pending.
        let guard = Withdrawn {
            requests: Arc::clone(self),
            request_id,
        };
        let response = answer.await.ok();
        drop(guard);
        response
    }

    async fn can_use_tool(self: &Arc<Self>, request: Value) -> Result<Value, String> {
        let tool_name = request
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
        let options = PermissionCallbackOptions::from_request(&request);
        let tool_use_id = options.tool_use_id.clone().unwrap_or_default();
        let cancelled = ApprovalResponse::cancelled();

        if tool_name == "AskUserQuestion" {
            let questions = user_input_questions(&input);
            let answers = match self.ask(RuntimeRequestBody::UserInput { questions }).await {
                Some(RuntimeResponse::Answers(answers)) => answers,
                Some(RuntimeResponse::Approval(response)) => {
                    return Ok(permission_result_from_decision(
                        &tool_name,
                        &response,
                        &input,
                        &tool_use_id,
                        None,
                        false,
                    ));
                }
                None => {
                    return Ok(permission_result_from_decision(
                        &tool_name,
                        &cancelled,
                        &input,
                        &tool_use_id,
                        None,
                        false,
                    ));
                }
            };
            let mut updated = input.as_object().cloned().unwrap_or_default();
            updated.insert(
                "answers".into(),
                Value::Object(user_input_answers(&answers)),
            );
            return Ok(json!({
                "behavior": "allow",
                "updatedInput": updated,
                "toolUseID": tool_use_id,
            }));
        }

        let (permission_mode, managed_ceiling, turn) = {
            let state = self.state();
            (
                state.permission_mode.unwrap_or(PermissionMode::Default),
                state.managed_ceiling,
                state.active_turn.clone(),
            )
        };
        if tool_name == "ExitPlanMode" {
            if let (Some(text), Some(provider_turn_id)) = (proposed_plan(&input), turn) {
                let _ = self.events.send(ClaudeEvent::PlanProposed {
                    provider_turn_id,
                    text,
                });
            }
        }
        let summary = summarize_tool_request(&tool_name, &input);
        let shown = approval_presentation(permission_mode, &summary, &options);
        let body = RuntimeRequestBody::Approval {
            request_kind: classify_native_tool(&tool_name).request_kind,
            tool_name: tool_name.clone(),
            summary,
            input: input.clone(),
            reason: shown.reason,
            full_access_override: shown.full_access_override,
            options: shown.options,
        };
        let response = match self.ask(body).await {
            Some(RuntimeResponse::Approval(response)) => response,
            // Answers make no sense for an approval; treat them as a refusal.
            Some(RuntimeResponse::Answers(_)) => {
                ApprovalResponse::new(ProviderApprovalDecision::Decline)
            }
            None => cancelled,
        };
        Ok(permission_result_from_decision(
            &tool_name,
            &response,
            &input,
            &tool_use_id,
            options.suggestions.as_deref(),
            managed_ceiling,
        ))
    }

    async fn elicitation(self: &Arc<Self>, request: Value) -> Result<Value, String> {
        let text = |key: &str| {
            request
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let body = RuntimeRequestBody::McpElicitation {
            server_name: text("mcp_server_name"),
            message: text("message"),
            options: mcp_elicitation_options(),
        };
        let decision = match self.ask(body).await {
            Some(RuntimeResponse::Approval(response)) => response.decision,
            _ => ProviderApprovalDecision::Cancel,
        };
        // Claude nests the MCP request; older CLIs send its fields at the top level.
        let payload = json!({
            "mode": request.get("mode").cloned().unwrap_or(json!("form")),
            "requestedSchema": request.get("requested_schema").or_else(|| request.get("requestedSchema")).cloned(),
        });
        Ok(elicitation_result_from_decision(&payload, &decision))
    }
}

struct Withdrawn {
    requests: Arc<RuntimeRequests>,
    request_id: String,
}

impl Drop for Withdrawn {
    fn drop(&mut self) {
        let pending = self.requests.state().pending.remove(&self.request_id);
        if let Some(pending) = pending {
            self.requests.emit(
                &self.request_id,
                pending.provider_turn_id,
                RuntimeRequestStatus::Cancelled,
                None,
                None,
            );
        }
    }
}

/// The control handler a session installs on its queries.
pub struct RequestHandler(pub Arc<RuntimeRequests>);

#[async_trait]
impl ControlHandler for RequestHandler {
    async fn handle(&self, subtype: &str, request: Value) -> Result<Value, String> {
        match subtype {
            "can_use_tool" => self.0.can_use_tool(request).await,
            "elicitation" => self.0.elicitation(request).await,
            // Hooks are registered only to observe; every one lets Claude continue.
            "hook_callback" => Ok(json!({ "continue": true })),
            other => Err(format!("Unsupported control request: {other}")),
        }
    }
}
