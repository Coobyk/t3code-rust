//! Commands decide events.
//!
//! A decision is a pure function of the command, the thread's projection,
//! and a [`DecisionContext`] carrying the current time and fresh event ids.
//! It returns the events to append and the effects to enqueue, or the reason
//! the command is refused. Nothing is persisted or executed here.

mod thread;

use t3rs_contracts::{CommandId, DateTimeUtc, EventId, OrchestrationV2DomainEvent, ThreadId};

use crate::effect::PendingEffect;

pub use thread::{
    decide_thread_command, next_thread_state, thread_event_type, ThreadFacts, ThreadMutation,
};

/// Supplies event ids. Implementations decide the id scheme; core never
/// generates randomness itself.
pub trait EventIdSource {
    fn next_event_id(&mut self) -> EventId;
}

impl<F: FnMut() -> EventId> EventIdSource for F {
    fn next_event_id(&mut self) -> EventId {
        self()
    }
}

/// Everything a decision may not look up for itself.
pub struct DecisionContext<'a> {
    /// The instant the command is decided at, as an ISO-8601 UTC timestamp.
    pub now: DateTimeUtc,
    pub event_ids: &'a mut dyn EventIdSource,
}

/// What a command produced: events to append, then effects to enqueue.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Decision {
    pub events: Vec<OrchestrationV2DomainEvent>,
    pub effects: Vec<PendingEffect>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecideError {
    /// Upstream `OrchestratorDispatchError`: the command is refused as stated.
    #[error("{command_type} rejected: {cause}")]
    Rejected {
        command_id: CommandId,
        command_type: &'static str,
        cause: String,
    },
    /// The projection passed in belongs to another thread.
    #[error(
        "command targets thread {command_thread_id} but the projection is {projection_thread_id}"
    )]
    ThreadMismatch {
        command_thread_id: ThreadId,
        projection_thread_id: ThreadId,
    },
    /// `now` in the context is not a parseable timestamp.
    #[error("decision time `{0}` is not an ISO-8601 timestamp")]
    InvalidNow(String),
    /// The command is not decided by this crate yet.
    #[error("{command_type} is not decided by t3rs-core yet")]
    Unsupported { command_type: String },
}
