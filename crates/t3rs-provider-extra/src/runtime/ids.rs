//! Deterministic and random identifier derivation shared by every adapter.
//!
//! Ids are colon-joined, with each part percent-encoded the way
//! `encodeURIComponent` does, so ids written by upstream stay addressable.

use sha2::{Digest, Sha256};
use t3rs_contracts::{
    MessageId, NodeId, ProviderDriverKind, ProviderInstanceId, ProviderSessionId, ProviderThreadId,
    ProviderTurnId, RunId, RuntimeRequestId, ThreadId, TurnItemId,
};

/// `encodeURIComponent`: everything but `A-Za-z0-9-_.!~*'()` is percent-encoded as UTF-8.
pub fn encode_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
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
            | b')' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

pub fn join_id(prefix: &str, parts: &[&str]) -> String {
    let mut out = String::from(prefix);
    for part in parts {
        out.push(':');
        out.push_str(&encode_part(part));
    }
    out
}

/// One shared provider session per provider instance.
pub fn provider_session(instance: &ProviderInstanceId) -> ProviderSessionId {
    ProviderSessionId::new(join_id(
        "provider-session",
        &["provider-instance", instance.as_str(), "shared"],
    ))
}

fn native_thread_parts<'a>(
    driver: &'a ProviderDriverKind,
    instance: Option<&'a ProviderInstanceId>,
    native_thread_id: &'a str,
) -> Vec<&'a str> {
    let mut parts = vec!["provider", driver.as_str()];
    if let Some(instance) = instance {
        parts.push("provider-instance");
        parts.push(instance.as_str());
    }
    parts.push("native-thread");
    parts.push(native_thread_id);
    parts
}

pub fn provider_thread(
    driver: &ProviderDriverKind,
    instance: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ProviderThreadId {
    ProviderThreadId::new(join_id(
        "provider-thread",
        &native_thread_parts(driver, instance, native_thread_id),
    ))
}

pub fn thread_from_provider_thread(
    driver: &ProviderDriverKind,
    instance: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ThreadId {
    ThreadId::new(join_id(
        "thread",
        &native_thread_parts(driver, instance, native_thread_id),
    ))
}

/// Subagent thread ids are hashed: agents quote them back to thread tools and
/// the native id often nests the parent's encoded ids.
pub fn subagent_thread(
    driver: &ProviderDriverKind,
    instance: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ThreadId {
    let legacy = thread_from_provider_thread(driver, instance, native_thread_id);
    let digest = Sha256::digest(legacy.as_str().as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    ThreadId::new(format!("thread:subagent:{hex}"))
}

pub fn reimported_provider_thread(
    provider_thread_id: &ProviderThreadId,
    thread_id: &ThreadId,
) -> ProviderThreadId {
    ProviderThreadId::new(join_id(
        "provider-thread",
        &["reimport", thread_id.as_str(), provider_thread_id.as_str()],
    ))
}

pub fn provider_turn(driver: &ProviderDriverKind, native_turn_id: &str) -> ProviderTurnId {
    ProviderTurnId::new(join_id(
        "provider-turn",
        &["provider", driver.as_str(), "native-turn", native_turn_id],
    ))
}

pub fn node_from_provider_item(driver: &ProviderDriverKind, native_item_id: &str) -> NodeId {
    NodeId::new(join_id(
        "node",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
}

pub fn message_from_provider_item(driver: &ProviderDriverKind, native_item_id: &str) -> MessageId {
    MessageId::new(join_id(
        "message",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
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

pub fn user_turn_item(message_id: &MessageId) -> TurnItemId {
    TurnItemId::new(join_id("turn-item", &["message", message_id.as_str()]))
}

pub fn approval_node(request_id: &RuntimeRequestId) -> NodeId {
    NodeId::new(join_id("node", &["runtime-request", request_id.as_str()]))
}

pub fn approval_turn_item(request_id: &RuntimeRequestId) -> TurnItemId {
    TurnItemId::new(join_id(
        "turn-item",
        &["runtime-request", request_id.as_str()],
    ))
}

pub fn root_node(run_id: &RunId) -> NodeId {
    NodeId::new(join_id("node", &["run", run_id.as_str(), "root"]))
}

/// Source of the random suffix for allocated ids; tests inject a counter.
pub trait IdSource: Send + Sync {
    fn uuid(&self) -> String;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RandomIds;

impl IdSource for RandomIds {
    fn uuid(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

/// Deterministic ids for tests: `00000000-0000-4000-8000-<counter>`.
#[derive(Debug, Default)]
pub struct SequentialIds(std::sync::atomic::AtomicU64);

impl IdSource for SequentialIds {
    fn uuid(&self) -> String {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        format!("00000000-0000-4000-8000-{n:012}")
    }
}

pub fn runtime_request(
    ids: &dyn IdSource,
    driver: &ProviderDriverKind,
    provider_turn_id: Option<&ProviderTurnId>,
    native_request_id: Option<&str>,
) -> RuntimeRequestId {
    let uuid = ids.uuid();
    let mut parts = vec!["provider", driver.as_str()];
    if let Some(turn) = provider_turn_id {
        parts.push("provider-turn");
        parts.push(turn.as_str());
    }
    if let Some(native) = native_request_id {
        parts.push("native-request");
        parts.push(native);
    }
    parts.push(&uuid);
    RuntimeRequestId::new(join_id("runtime-request", &parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_encode_uri_component() {
        assert_eq!(encode_part("a b/c:é!~*'()"), "a%20b%2Fc%3A%C3%A9!~*'()");
    }

    #[test]
    fn derives_upstream_shaped_ids() {
        let driver = ProviderDriverKind::new("pi");
        let instance = ProviderInstanceId::new("pi main");
        assert_eq!(
            provider_session(&instance).as_str(),
            "provider-session:provider-instance:pi%20main:shared"
        );
        assert_eq!(
            provider_thread(&driver, Some(&instance), "/tmp/s.jsonl").as_str(),
            "provider-thread:provider:pi:provider-instance:pi%20main:native-thread:%2Ftmp%2Fs.jsonl"
        );
        assert_eq!(
            provider_turn(&driver, "t1").as_str(),
            "provider-turn:provider:pi:native-turn:t1"
        );
        let sub = subagent_thread(&driver, None, "child");
        assert!(sub.as_str().starts_with("thread:subagent:"));
        assert_eq!(sub.as_str().len(), "thread:subagent:".len() + 16);
    }

    #[test]
    fn runtime_request_ids_carry_scope_and_suffix() {
        let ids = SequentialIds::default();
        let driver = ProviderDriverKind::new("kiro");
        let id = runtime_request(&ids, &driver, None, Some("7"));
        assert_eq!(
            id.as_str(),
            "runtime-request:provider:kiro:native-request:7:00000000-0000-4000-8000-000000000001"
        );
    }
}
