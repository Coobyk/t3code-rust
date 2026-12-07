//! The boundary between the interface and whatever carries it to a server.
//!
//! The interface never performs I/O. It queues `HostCommand`s and is told what happened
//! through `HostEvent`s, so a transport, a test or a recorded session can drive it.

use serde_json::Value;

use crate::connection::{Effect, Event};
use crate::sync::outbox::DeliveryError;

#[derive(Debug, Clone, PartialEq)]
pub enum HostCommand {
    /// A supervisor effect for this environment's connection.
    Connection {
        environment_id: String,
        effect: Effect,
    },
    /// Follow the shell stream. `after_sequence` resumes; `None` asks for a snapshot.
    SubscribeShell {
        environment_id: String,
        after_sequence: Option<u64>,
    },
    SubscribeThread {
        environment_id: String,
        thread_id: String,
        after_sequence: Option<u64>,
    },
    UnsubscribeThread {
        environment_id: String,
        thread_id: String,
    },
    /// Dispatch an orchestration command. Answered by `CommandDelivered` or `CommandFailed`.
    Dispatch {
        environment_id: String,
        command_id: String,
        command: Value,
    },
    /// Write the drafts under `composer::drafts::DRAFT_STORAGE_KEY`, off the UI thread.
    PersistDrafts {
        json: String,
    },
    OpenSideChat {
        environment_id: String,
        thread_id: String,
        prompt: String,
    },
    ShowUsageLimits {
        environment_id: String,
    },
    SendProviderFeedback {
        environment_id: String,
        thread_id: String,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Tick {
        now_ms: u64,
    },
    Connection {
        environment_id: String,
        event: Event,
    },
    ShellItem {
        environment_id: String,
        item: Value,
    },
    ShellFailed {
        environment_id: String,
        message: String,
    },
    ThreadItem {
        environment_id: String,
        thread_id: String,
        item: Value,
    },
    ThreadFailed {
        environment_id: String,
        thread_id: String,
        message: String,
    },
    CommandDelivered {
        command_id: String,
    },
    CommandFailed {
        command_id: String,
        error: DeliveryError,
        message: String,
    },
}
