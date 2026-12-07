//! Builders for the contract rows adapters emit.
//!
//! Turn items are assembled as JSON and decoded into the generated contract
//! types, so a row that would not survive the wire is rejected here rather
//! than at a client.

use serde_json::{json, Map, Value};
use t3rs_contracts::{
    DateTimeUtc, NodeId, OrchestrationV2ProviderCapabilities, OrchestrationV2ProviderRef,
    OrchestrationV2ProviderSession, OrchestrationV2ProviderSessionStatus,
    OrchestrationV2ProviderThread, OrchestrationV2ProviderThreadStatus,
    OrchestrationV2ProviderTurn, OrchestrationV2ProviderTurnStatus, OrchestrationV2RuntimeRequest,
    OrchestrationV2TurnItem, ProviderDriverKind, ProviderInstanceId, ProviderSessionId,
    ProviderThreadId, ProviderTurnId, RunAttemptId, RunId, ThreadId, TurnItemId,
};

use super::error::{Cause, ProviderAdapterError};

pub fn decode_capabilities(value: Value) -> OrchestrationV2ProviderCapabilities {
    serde_json::from_value(value).expect("static provider capabilities match the contract")
}

pub fn provider_ref(
    driver: &ProviderDriverKind,
    native_id: impl Into<String>,
    strength: &str,
) -> OrchestrationV2ProviderRef {
    serde_json::from_value(json!({
        "driver": driver,
        "nativeId": native_id.into(),
        "strength": strength,
    }))
    .expect("provider ref matches the contract")
}

pub struct SessionRow<'a> {
    pub id: &'a ProviderSessionId,
    pub driver: &'a ProviderDriverKind,
    pub instance_id: &'a ProviderInstanceId,
    pub status: OrchestrationV2ProviderSessionStatus,
    pub cwd: &'a str,
    pub model: Option<&'a str>,
    pub capabilities: &'a OrchestrationV2ProviderCapabilities,
    pub created_at: &'a DateTimeUtc,
    pub updated_at: &'a DateTimeUtc,
    pub last_error: Option<&'a str>,
}

pub fn provider_session(row: SessionRow<'_>) -> OrchestrationV2ProviderSession {
    OrchestrationV2ProviderSession {
        id: row.id.clone(),
        driver: row.driver.clone(),
        provider_instance_id: row.instance_id.clone(),
        status: row.status,
        cwd: row.cwd.to_owned(),
        model: row.model.map(str::to_owned),
        capabilities: row.capabilities.clone(),
        extension_statuses: None,
        startup_phase: None,
        startup_phase_thread_id: None,
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        last_error: row.last_error.map(str::to_owned),
    }
}

pub struct ThreadRow<'a> {
    pub id: ProviderThreadId,
    pub driver: &'a ProviderDriverKind,
    pub instance_id: &'a ProviderInstanceId,
    pub provider_session_id: Option<&'a ProviderSessionId>,
    pub app_thread_id: Option<&'a ThreadId>,
    pub owner_node_id: Option<&'a NodeId>,
    pub native_thread_id: Option<&'a str>,
    pub status: OrchestrationV2ProviderThreadStatus,
    pub now: &'a DateTimeUtc,
}

pub fn provider_thread(row: ThreadRow<'_>) -> OrchestrationV2ProviderThread {
    OrchestrationV2ProviderThread {
        id: row.id,
        driver: row.driver.clone(),
        provider_instance_id: row.instance_id.clone(),
        provider_session_id: row.provider_session_id.cloned(),
        app_thread_id: row.app_thread_id.cloned(),
        owner_node_id: row.owner_node_id.cloned(),
        native_thread_ref: row
            .native_thread_id
            .map(|id| provider_ref(row.driver, id, "strong")),
        native_conversation_head_ref: None,
        status: row.status,
        first_run_ordinal: None,
        last_run_ordinal: None,
        handoff_ids: Vec::new(),
        forked_from: None,
        pending_background_tasks: None,
        context_usage: None,
        native_metadata: None,
        goal: None,
        created_at: row.now.clone(),
        updated_at: row.now.clone(),
    }
}

pub struct TurnRow<'a> {
    pub id: ProviderTurnId,
    pub provider_thread_id: &'a ProviderThreadId,
    pub node_id: &'a NodeId,
    pub run_attempt_id: Option<&'a RunAttemptId>,
    pub native_turn_ref: Option<OrchestrationV2ProviderRef>,
    pub ordinal: u64,
    pub status: OrchestrationV2ProviderTurnStatus,
    pub started_at: Option<&'a DateTimeUtc>,
}

pub fn provider_turn(row: TurnRow<'_>) -> OrchestrationV2ProviderTurn {
    OrchestrationV2ProviderTurn {
        id: row.id,
        provider_thread_id: row.provider_thread_id.clone(),
        node_id: row.node_id.clone(),
        run_attempt_id: row.run_attempt_id.cloned(),
        native_turn_ref: row.native_turn_ref,
        native_thread_ref: None,
        ordinal: row.ordinal,
        status: row.status,
        started_at: row.started_at.cloned(),
        completed_at: None,
        token_usage: None,
        turn_token_usage: None,
        model: None,
        prompt_dropped: None,
    }
}

/// The ids every turn item of one provider turn shares.
#[derive(Debug, Clone)]
pub struct ItemScope {
    pub driver: ProviderDriverKind,
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub provider_thread_id: ProviderThreadId,
    pub provider_turn_id: Option<ProviderTurnId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Interrupted,
    Cancelled,
    Declined,
}

impl ItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Cancelled => "cancelled",
            Self::Declined => "declined",
        }
    }

    pub fn is_settled(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }
}

/// The fields common to every turn item; `body` supplies `type` and the rest.
pub struct ItemRow<'a> {
    pub id: &'a TurnItemId,
    pub native_item_id: Option<&'a str>,
    pub parent_item_id: Option<&'a TurnItemId>,
    pub ordinal: u64,
    pub status: ItemStatus,
    pub title: Option<&'a str>,
    pub started_at: &'a DateTimeUtc,
    pub updated_at: &'a DateTimeUtc,
}

pub fn turn_item(
    scope: &ItemScope,
    row: ItemRow<'_>,
    body: Value,
) -> Result<OrchestrationV2TurnItem, ProviderAdapterError> {
    let mut value = Map::new();
    value.insert("id".into(), json!(row.id));
    value.insert("threadId".into(), json!(scope.thread_id));
    value.insert("runId".into(), json!(scope.run_id));
    value.insert("nodeId".into(), json!(scope.node_id));
    value.insert("providerThreadId".into(), json!(scope.provider_thread_id));
    value.insert("providerTurnId".into(), json!(scope.provider_turn_id));
    value.insert(
        "nativeItemRef".into(),
        match row.native_item_id {
            Some(native) => json!(provider_ref(&scope.driver, native, "strong")),
            None => Value::Null,
        },
    );
    value.insert("parentItemId".into(), json!(row.parent_item_id));
    value.insert("ordinal".into(), json!(row.ordinal));
    value.insert("status".into(), json!(row.status.as_str()));
    value.insert("title".into(), json!(row.title));
    value.insert("startedAt".into(), json!(row.started_at));
    value.insert(
        "completedAt".into(),
        if row.status.is_settled() {
            json!(row.updated_at)
        } else {
            Value::Null
        },
    );
    value.insert("updatedAt".into(), json!(row.updated_at));
    if let Value::Object(body) = body {
        value.extend(body);
    }
    serde_json::from_value(Value::Object(value)).map_err(|error| ProviderAdapterError::Protocol {
        driver: scope.driver.clone(),
        detail: "turn item did not match the contract".to_owned(),
        reason: None,
        cause: Some(Cause::opaque(error)),
    })
}

pub struct RuntimeRequestRow<'a> {
    pub id: &'a t3rs_contracts::RuntimeRequestId,
    pub node_id: &'a NodeId,
    pub provider_turn_id: Option<&'a ProviderTurnId>,
    pub native_request_id: Option<&'a str>,
    /// `command`, `file-read`, `file-change`, `permission`, `user_input`, …
    pub kind: &'a str,
    /// `pending`, `resolved`, `expired` or `cancelled`.
    pub status: &'a str,
    pub response_capability: ResponseCapability<'a>,
    pub created_at: &'a DateTimeUtc,
    pub resolved_at: Option<&'a DateTimeUtc>,
}

/// How a pending request can still be answered.
#[derive(Debug, Clone, Copy)]
pub enum ResponseCapability<'a> {
    /// The owning session is alive and waiting on the answer.
    Live {
        provider_session_id: &'a ProviderSessionId,
        supports_feedback: bool,
    },
    /// The answer is delivered as the next user message.
    Message,
    NotResumable {
        reason: &'a str,
    },
}

impl ResponseCapability<'_> {
    fn to_value(self) -> Value {
        match self {
            Self::Live {
                provider_session_id,
                supports_feedback,
            } => {
                let mut value = json!({"type": "live", "providerSessionId": provider_session_id});
                if supports_feedback {
                    value["supportsFeedback"] = json!(true);
                }
                value
            }
            Self::Message => json!({"type": "message"}),
            Self::NotResumable { reason } => json!({"type": "not_resumable", "reason": reason}),
        }
    }
}

pub fn runtime_request(
    driver: &ProviderDriverKind,
    row: RuntimeRequestRow<'_>,
    extra: Value,
) -> OrchestrationV2RuntimeRequest {
    let mut value = json!({
        "id": row.id,
        "nodeId": row.node_id,
        "providerTurnId": row.provider_turn_id,
        "nativeRequestRef": row.native_request_id.map(|id| provider_ref(driver, id, "strong")),
        "kind": row.kind,
        "status": row.status,
        "responseCapability": row.response_capability.to_value(),
        "createdAt": row.created_at,
        "resolvedAt": row.resolved_at,
    });
    if let (Value::Object(target), Value::Object(extra)) = (&mut value, extra) {
        target.extend(extra);
    }
    serde_json::from_value(value).expect("runtime request matches the contract")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> ItemScope {
        ItemScope {
            driver: ProviderDriverKind::new("pi"),
            thread_id: ThreadId::new("thread"),
            run_id: Some(RunId::new("run")),
            node_id: Some(NodeId::new("node")),
            provider_thread_id: ProviderThreadId::new("pt"),
            provider_turn_id: Some(ProviderTurnId::new("turn")),
        }
    }

    #[test]
    fn builds_contract_valid_items_and_rejects_invalid_ones() {
        let now = "2026-01-01T00:00:00.000Z".to_owned();
        let id = TurnItemId::new("item");
        let row = || ItemRow {
            id: &id,
            native_item_id: Some("native"),
            parent_item_id: None,
            ordinal: 1,
            status: ItemStatus::Completed,
            title: Some("Ran command"),
            started_at: &now,
            updated_at: &now,
        };
        let item = turn_item(
            &scope(),
            row(),
            json!({"type": "command_execution", "input": "ls", "exitCode": 0}),
        )
        .unwrap();
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["type"], "command_execution");
        assert_eq!(value["completedAt"], now);
        assert_eq!(value["nativeItemRef"]["nativeId"], "native");

        let invalid = turn_item(&scope(), row(), json!({"type": "command_execution"}));
        assert!(matches!(
            invalid,
            Err(ProviderAdapterError::Protocol { .. })
        ));
    }

    #[test]
    fn runtime_request_rows_decode() {
        let now = "2026-01-01T00:00:00.000Z".to_owned();
        let request = runtime_request(
            &ProviderDriverKind::new("pi"),
            RuntimeRequestRow {
                id: &t3rs_contracts::RuntimeRequestId::new("req"),
                node_id: &NodeId::new("node"),
                provider_turn_id: None,
                native_request_id: Some("7"),
                kind: "command",
                status: "pending",
                response_capability: ResponseCapability::Live {
                    provider_session_id: &ProviderSessionId::new("session"),
                    supports_feedback: true,
                },
                created_at: &now,
                resolved_at: None,
            },
            json!({}),
        );
        assert!(request.resolved_at.is_none());
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["responseCapability"]["type"], "live");
        assert_eq!(value["responseCapability"]["supportsFeedback"], true);
    }
}
