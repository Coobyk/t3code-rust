//! Orchestration id allocation and derivation.
//!
//! Derived ids are pure functions of their inputs so replays, retries and resumed
//! sessions land on the same rows. Allocated ids add a random UUID.

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use t3rs_contracts::{
    CheckpointId, CheckpointScopeId, CommandId, ContextHandoffId, ContextTransferId, EventId,
    MessageId, NodeId, PlanId, ProjectId, ProviderDriverKind, ProviderInstanceId,
    ProviderSessionId, ProviderThreadId, ProviderTurnId, RawEventId, RunAttemptId, RunId,
    RuntimeRequestId, ThreadId, TurnItemId,
};

/// `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded.
pub fn encode_part(part: &str) -> String {
    let mut encoded = String::with_capacity(part.len());
    for byte in part.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn join_id(prefix: &str, parts: &[&str]) -> String {
    let mut id = String::from(prefix);
    for part in parts {
        id.push(':');
        id.push_str(&encode_part(part));
    }
    id
}

/// A random RFC 4122 version 4 UUID.
pub fn random_uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn native_thread_parts<'a>(
    driver: &'a ProviderDriverKind,
    provider_instance_id: Option<&'a ProviderInstanceId>,
    native_thread_id: &'a str,
) -> Vec<&'a str> {
    let mut parts = vec!["provider", driver.as_str()];
    if let Some(instance) = provider_instance_id {
        parts.extend(["provider-instance", instance.as_str()]);
    }
    parts.extend(["native-thread", native_thread_id]);
    parts
}

pub fn derive_thread_from_provider_thread(
    driver: &ProviderDriverKind,
    provider_instance_id: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ThreadId {
    ThreadId::new(join_id(
        "thread",
        &native_thread_parts(driver, provider_instance_id, native_thread_id),
    ))
}

pub fn derive_provider_thread(
    driver: &ProviderDriverKind,
    provider_instance_id: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ProviderThreadId {
    ProviderThreadId::new(join_id(
        "provider-thread",
        &native_thread_parts(driver, provider_instance_id, native_thread_id),
    ))
}

pub fn derive_reimported_provider_thread(
    provider_thread_id: &ProviderThreadId,
    thread_id: &ThreadId,
) -> ProviderThreadId {
    ProviderThreadId::new(join_id(
        "provider-thread",
        &["reimport", thread_id.as_str(), provider_thread_id.as_str()],
    ))
}

const DELEGATED_TASK_THREAD_PREFIX: &str = "thread:delegated-task:";

pub fn is_delegated_task_thread(thread_id: &ThreadId) -> bool {
    thread_id.as_str().starts_with(DELEGATED_TASK_THREAD_PREFIX)
}

/// Pure id derivation. `legacy_subagent_threads` holds subagent threads already stored
/// under the long legacy id, which keep it.
#[derive(Debug, Clone, Default)]
pub struct IdDerive {
    legacy_subagent_threads: HashSet<String>,
}

impl IdDerive {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_legacy_subagent_threads(legacy: impl IntoIterator<Item = String>) -> Self {
        Self {
            legacy_subagent_threads: legacy.into_iter().collect(),
        }
    }

    pub fn provider_session(&self, provider_instance_id: &ProviderInstanceId) -> ProviderSessionId {
        ProviderSessionId::new(join_id(
            "provider-session",
            &["provider-instance", provider_instance_id.as_str(), "shared"],
        ))
    }

    pub fn delegated_task_node(&self, command_id: &CommandId) -> NodeId {
        NodeId::new(join_id("node", &["delegated-task", command_id.as_str()]))
    }

    pub fn delegated_task_thread(&self, command_id: &CommandId) -> ThreadId {
        ThreadId::new(format!(
            "{DELEGATED_TASK_THREAD_PREFIX}{}",
            encode_part(command_id.as_str())
        ))
    }

    pub fn delegated_task_message(&self, command_id: &CommandId) -> MessageId {
        MessageId::new(join_id("message", &["delegated-task", command_id.as_str()]))
    }

    pub fn delegated_task_turn_item(&self, command_id: &CommandId) -> TurnItemId {
        TurnItemId::new(join_id(
            "turn-item",
            &["delegated-task", command_id.as_str()],
        ))
    }

    pub fn created_thread_turn_item(&self, command_id: &CommandId) -> TurnItemId {
        TurnItemId::new(join_id(
            "turn-item",
            &["created-thread", command_id.as_str()],
        ))
    }

    pub fn thread_from_provider_thread(
        &self,
        driver: &ProviderDriverKind,
        native_thread_id: &str,
        provider_instance_id: Option<&ProviderInstanceId>,
    ) -> ThreadId {
        derive_thread_from_provider_thread(driver, provider_instance_id, native_thread_id)
    }

    /// Agents quote subagent thread ids back to thread tools, and the native id often
    /// nests the parent's encoded ids, so it is hashed to a short stable id.
    pub fn subagent_thread(
        &self,
        driver: &ProviderDriverKind,
        native_thread_id: &str,
        provider_instance_id: Option<&ProviderInstanceId>,
    ) -> ThreadId {
        let legacy =
            derive_thread_from_provider_thread(driver, provider_instance_id, native_thread_id);
        if self.legacy_subagent_threads.contains(legacy.as_str()) {
            return legacy;
        }
        let digest = Sha256::digest(legacy.as_str().as_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        ThreadId::new(format!("thread:subagent:{hex}"))
    }

    pub fn run(&self, thread_id: &ThreadId, ordinal: u64) -> RunId {
        RunId::new(join_id(
            "run",
            &[
                "thread",
                thread_id.as_str(),
                "ordinal",
                &ordinal.to_string(),
            ],
        ))
    }

    pub fn run_attempt(&self, run_id: &RunId, attempt_ordinal: u64) -> RunAttemptId {
        RunAttemptId::new(join_id(
            "run-attempt",
            &[
                "run",
                run_id.as_str(),
                "attempt",
                &attempt_ordinal.to_string(),
            ],
        ))
    }

    pub fn root_node(&self, run_id: &RunId) -> NodeId {
        NodeId::new(join_id("node", &["run", run_id.as_str(), "root"]))
    }

    pub fn root_node_attempt(&self, run_id: &RunId, attempt_ordinal: u64) -> NodeId {
        NodeId::new(join_id(
            "node",
            &[
                "run",
                run_id.as_str(),
                "attempt",
                &attempt_ordinal.to_string(),
                "root",
            ],
        ))
    }

    pub fn user_turn_item(&self, message_id: &MessageId) -> TurnItemId {
        TurnItemId::new(join_id("turn-item", &["message", message_id.as_str()]))
    }

    pub fn run_signal_turn_item(&self, run_id: &RunId, signal: &str) -> TurnItemId {
        TurnItemId::new(join_id(
            "turn-item",
            &["run", run_id.as_str(), "signal", signal],
        ))
    }

    pub fn provider_thread(
        &self,
        driver: &ProviderDriverKind,
        native_thread_id: &str,
        provider_instance_id: Option<&ProviderInstanceId>,
    ) -> ProviderThreadId {
        derive_provider_thread(driver, provider_instance_id, native_thread_id)
    }

    pub fn provider_turn(
        &self,
        driver: &ProviderDriverKind,
        native_turn_id: &str,
    ) -> ProviderTurnId {
        ProviderTurnId::new(join_id(
            "provider-turn",
            &["provider", driver.as_str(), "native-turn", native_turn_id],
        ))
    }

    pub fn node_from_provider_item(
        &self,
        driver: &ProviderDriverKind,
        native_item_id: &str,
    ) -> NodeId {
        NodeId::new(join_id(
            "node",
            &["provider", driver.as_str(), "native-item", native_item_id],
        ))
    }

    pub fn message_from_provider_item(
        &self,
        driver: &ProviderDriverKind,
        native_item_id: &str,
    ) -> MessageId {
        MessageId::new(join_id(
            "message",
            &["provider", driver.as_str(), "native-item", native_item_id],
        ))
    }

    pub fn turn_item_from_provider_item(
        &self,
        driver: &ProviderDriverKind,
        native_item_id: &str,
    ) -> TurnItemId {
        turn_item_from_provider_item(driver, native_item_id)
    }

    pub fn approval_node(&self, request_id: &RuntimeRequestId) -> NodeId {
        NodeId::new(join_id("node", &["runtime-request", request_id.as_str()]))
    }

    pub fn approval_turn_item(&self, request_id: &RuntimeRequestId) -> TurnItemId {
        TurnItemId::new(join_id(
            "turn-item",
            &["runtime-request", request_id.as_str()],
        ))
    }
}

pub fn turn_item_from_provider_item(
    driver: &ProviderDriverKind,
    native_item_id: &str,
) -> TurnItemId {
    TurnItemId::new(join_id(
        "turn-item",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
}

/// Source of the random suffix of allocated ids; tests inject a deterministic one.
pub trait UuidSource: Send + Sync {
    fn next_uuid(&self) -> String;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RandomUuidSource;

impl UuidSource for RandomUuidSource {
    fn next_uuid(&self) -> String {
        random_uuid_v4()
    }
}

/// Counter-based ids for deterministic tests.
#[derive(Debug, Default)]
pub struct SequentialUuidSource(std::sync::atomic::AtomicU64);

impl UuidSource for SequentialUuidSource {
    fn next_uuid(&self) -> String {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("00000000-0000-4000-8000-{n:012x}")
    }
}

/// Allocates and derives orchestration ids.
#[derive(Clone)]
pub struct IdAllocator {
    uuids: std::sync::Arc<dyn UuidSource>,
    pub derive: IdDerive,
}

impl Default for IdAllocator {
    fn default() -> Self {
        Self::new(std::sync::Arc::new(RandomUuidSource))
    }
}

impl IdAllocator {
    pub fn new(uuids: std::sync::Arc<dyn UuidSource>) -> Self {
        Self {
            uuids,
            derive: IdDerive::new(),
        }
    }

    pub fn with_legacy_subagent_threads(
        mut self,
        legacy: impl IntoIterator<Item = String>,
    ) -> Self {
        self.derive = IdDerive::with_legacy_subagent_threads(legacy);
        self
    }

    fn random(&self, prefix: &str, parts: &[&str]) -> String {
        let uuid = self.uuids.next_uuid();
        let mut all: Vec<&str> = parts.to_vec();
        all.push(&uuid);
        join_id(prefix, &all)
    }

    pub fn command(&self, fixture_name: &str, command_name: &str) -> CommandId {
        CommandId::new(self.random("command", &["fixture", fixture_name, command_name]))
    }

    pub fn event(
        &self,
        thread_id: Option<&ThreadId>,
        command_id: Option<&CommandId>,
        provider_session_id: Option<&ProviderSessionId>,
    ) -> EventId {
        let mut parts = Vec::new();
        if let Some(id) = thread_id {
            parts.extend(["thread", id.as_str()]);
        }
        if let Some(id) = command_id {
            parts.extend(["command", id.as_str()]);
        }
        if let Some(id) = provider_session_id {
            parts.extend(["provider-session", id.as_str()]);
        }
        EventId::new(self.random("event", &parts))
    }

    pub fn raw_event(
        &self,
        provider_session_id: &ProviderSessionId,
        method: Option<&str>,
    ) -> RawEventId {
        let mut parts = vec!["provider-session", provider_session_id.as_str()];
        if let Some(method) = method {
            parts.extend(["method", method]);
        }
        RawEventId::new(self.random("raw-event", &parts))
    }

    pub fn project(&self, fixture_name: &str) -> ProjectId {
        ProjectId::new(self.random("project", &["fixture", fixture_name]))
    }

    pub fn thread(&self, fixture_name: Option<&str>, project_id: Option<&ProjectId>) -> ThreadId {
        let mut parts = Vec::new();
        if let Some(name) = fixture_name {
            parts.extend(["fixture", name]);
        }
        if let Some(id) = project_id {
            parts.extend(["project", id.as_str()]);
        }
        ThreadId::new(self.random("thread", &parts))
    }

    pub fn message(&self, thread_id: &ThreadId, ordinal: u64) -> MessageId {
        MessageId::new(self.random(
            "message",
            &[
                "thread",
                thread_id.as_str(),
                "ordinal",
                &ordinal.to_string(),
            ],
        ))
    }

    pub fn provider_session(
        &self,
        provider_instance_id: &ProviderInstanceId,
        thread_id: &ThreadId,
    ) -> ProviderSessionId {
        ProviderSessionId::new(self.random(
            "provider-session",
            &[
                "provider-instance",
                provider_instance_id.as_str(),
                "thread",
                thread_id.as_str(),
            ],
        ))
    }

    pub fn runtime_request(
        &self,
        driver: &ProviderDriverKind,
        provider_turn_id: Option<&ProviderTurnId>,
        native_request_id: Option<&str>,
    ) -> RuntimeRequestId {
        let mut parts = vec!["provider", driver.as_str()];
        if let Some(id) = provider_turn_id {
            parts.extend(["provider-turn", id.as_str()]);
        }
        if let Some(id) = native_request_id {
            parts.extend(["native-request", id]);
        }
        RuntimeRequestId::new(self.random("runtime-request", &parts))
    }

    pub fn checkpoint_scope(&self, thread_id: &ThreadId, name: &str) -> CheckpointScopeId {
        CheckpointScopeId::new(join_id(
            "checkpoint-scope",
            &["thread", thread_id.as_str(), "name", name],
        ))
    }

    pub fn checkpoint(&self, checkpoint_scope_id: &CheckpointScopeId, name: &str) -> CheckpointId {
        CheckpointId::new(join_id(
            "checkpoint",
            &["scope", checkpoint_scope_id.as_str(), "name", name],
        ))
    }

    pub fn context_handoff(
        &self,
        thread_id: &ThreadId,
        from: &ProviderInstanceId,
        to: &ProviderInstanceId,
    ) -> ContextHandoffId {
        ContextHandoffId::new(self.random(
            "context-handoff",
            &[
                "thread",
                thread_id.as_str(),
                "from-provider-instance",
                from.as_str(),
                "to-provider-instance",
                to.as_str(),
            ],
        ))
    }

    pub fn context_transfer(
        &self,
        source_thread_id: &ThreadId,
        target_thread_id: &ThreadId,
        kind: &str,
    ) -> ContextTransferId {
        ContextTransferId::new(self.random(
            "context-transfer",
            &[
                "type",
                kind,
                "source-thread",
                source_thread_id.as_str(),
                "target-thread",
                target_thread_id.as_str(),
            ],
        ))
    }

    pub fn plan(
        &self,
        thread_id: &ThreadId,
        driver: &ProviderDriverKind,
        run_id: Option<&RunId>,
    ) -> PlanId {
        let mut parts = vec!["thread", thread_id.as_str(), "provider", driver.as_str()];
        if let Some(id) = run_id {
            parts.extend(["run", id.as_str()]);
        }
        PlanId::new(self.random("plan", &parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_encode_uri_component() {
        assert_eq!(encode_part("a b/c:d(é)!"), "a%20b%2Fc%3Ad(%C3%A9)!");
    }

    #[test]
    fn derives_stable_ids() {
        let derive = IdDerive::new();
        let driver = ProviderDriverKind::new("codex");
        let instance = ProviderInstanceId::new("codex work");
        assert_eq!(
            derive.provider_thread(&driver, "native/1", Some(&instance)).as_str(),
            "provider-thread:provider:codex:provider-instance:codex%20work:native-thread:native%2F1"
        );
        assert_eq!(
            derive.provider_session(&instance).as_str(),
            "provider-session:provider-instance:codex%20work:shared"
        );
        let thread = ThreadId::new("thread:a");
        assert_eq!(
            derive.run(&thread, 3).as_str(),
            "run:thread:thread%3Aa:ordinal:3"
        );
        let command = CommandId::new("cmd:1");
        assert!(is_delegated_task_thread(
            &derive.delegated_task_thread(&command)
        ));
        assert!(!is_delegated_task_thread(&thread));
    }

    #[test]
    fn subagent_threads_hash_unless_legacy() {
        let driver = ProviderDriverKind::new("claudeAgent");
        let hashed = IdDerive::new().subagent_thread(&driver, "child", None);
        assert!(hashed.as_str().starts_with("thread:subagent:"));
        assert_eq!(hashed.as_str().len(), "thread:subagent:".len() + 16);
        let legacy = derive_thread_from_provider_thread(&driver, None, "child");
        let derive = IdDerive::with_legacy_subagent_threads([legacy.as_str().to_owned()]);
        assert_eq!(derive.subagent_thread(&driver, "child", None), legacy);
    }

    #[test]
    fn allocated_ids_embed_inputs_and_uuid() {
        let ids = IdAllocator::new(std::sync::Arc::new(SequentialUuidSource::default()));
        let thread = ThreadId::new("t1");
        let first = ids.event(Some(&thread), None, None);
        let second = ids.event(Some(&thread), None, None);
        assert!(first.as_str().starts_with("event:thread:t1:"));
        assert_ne!(first, second);
        assert_eq!(
            ids.checkpoint_scope(&thread, "root").as_str(),
            "checkpoint-scope:thread:t1:name:root"
        );
    }
}
