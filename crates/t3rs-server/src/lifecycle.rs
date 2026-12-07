//! Server lifecycle events: welcome, ready and legacy migration progress.

use std::sync::Mutex;

use t3rs_contracts::{
    ServerLifecycleLegacyThreadMigrationPayload, ServerLifecycleReadyPayload,
    ServerLifecycleStreamEvent, ServerLifecycleStreamLegacyThreadMigrationEvent,
    ServerLifecycleStreamReadyEvent, ServerLifecycleStreamWelcomeEvent,
    ServerLifecycleWelcomePayload,
};
use tokio::sync::{broadcast, watch};

pub const LIFECYCLE_EVENT_VERSION: i64 = 1;

/// A lifecycle event before the publisher assigns its sequence.
#[derive(Debug, Clone, PartialEq)]
pub enum LifecycleEventInput {
    Welcome(ServerLifecycleWelcomePayload),
    Ready(ServerLifecycleReadyPayload),
    LegacyThreadMigration(ServerLifecycleLegacyThreadMigrationPayload),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Welcome,
    Ready,
    LegacyThreadMigration,
}

fn kind(event: &ServerLifecycleStreamEvent) -> Kind {
    match event {
        ServerLifecycleStreamEvent::Welcome(_) => Kind::Welcome,
        ServerLifecycleStreamEvent::Ready(_) => Kind::Ready,
        ServerLifecycleStreamEvent::LegacyThreadMigration(_) => Kind::LegacyThreadMigration,
    }
}

impl LifecycleEventInput {
    fn with_sequence(self, sequence: u64) -> ServerLifecycleStreamEvent {
        let version = LIFECYCLE_EVENT_VERSION;
        match self {
            Self::Welcome(payload) => {
                ServerLifecycleStreamEvent::Welcome(ServerLifecycleStreamWelcomeEvent {
                    version,
                    sequence,
                    r#type: Default::default(),
                    payload,
                })
            }
            Self::Ready(payload) => {
                ServerLifecycleStreamEvent::Ready(ServerLifecycleStreamReadyEvent {
                    version,
                    sequence,
                    r#type: Default::default(),
                    payload,
                })
            }
            Self::LegacyThreadMigration(payload) => {
                ServerLifecycleStreamEvent::LegacyThreadMigration(
                    ServerLifecycleStreamLegacyThreadMigrationEvent {
                        version,
                        sequence,
                        r#type: Default::default(),
                        payload,
                    },
                )
            }
        }
    }
}

/// The latest event of each type, newest first, and the last sequence issued.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleSnapshot {
    pub sequence: u64,
    pub events: Vec<ServerLifecycleStreamEvent>,
}

pub struct ServerLifecycleEvents {
    state: Mutex<LifecycleSnapshot>,
    events: broadcast::Sender<ServerLifecycleStreamEvent>,
    ready: watch::Sender<bool>,
}

impl Default for ServerLifecycleEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerLifecycleEvents {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LifecycleSnapshot::default()),
            events: broadcast::channel(64).0,
            ready: watch::channel(false).0,
        }
    }

    /// Assigns the next sequence, replaces the retained event of the same
    /// type and notifies subscribers in sequence order.
    pub fn publish(&self, input: LifecycleEventInput) -> ServerLifecycleStreamEvent {
        // Sending under the lock keeps subscribers in sequence order.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sequence += 1;
        let event = input.with_sequence(state.sequence);
        let event_kind = kind(&event);
        state.events.retain(|entry| kind(entry) != event_kind);
        state.events.insert(0, event.clone());
        let _ = self.events.send(event.clone());
        if event_kind == Kind::Ready {
            self.ready.send_replace(true);
        }
        event
    }

    pub fn snapshot(&self) -> LifecycleSnapshot {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Events published after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<ServerLifecycleStreamEvent> {
        self.events.subscribe()
    }

    /// The snapshot and a subscription with no event lost or repeated between them.
    pub fn snapshot_and_subscribe(
        &self,
    ) -> (
        LifecycleSnapshot,
        broadcast::Receiver<ServerLifecycleStreamEvent>,
    ) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.clone(), self.events.subscribe())
    }

    /// Completes once the first ready event is published.
    pub async fn await_ready(&self) {
        let mut ready = self.ready.subscribe();
        let _ = ready.wait_for(|ready| *ready).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3rs_contracts::ServerLifecycleLegacyThreadMigrationPayloadStatus as Status;

    fn migration(status: Status) -> LifecycleEventInput {
        LifecycleEventInput::LegacyThreadMigration(ServerLifecycleLegacyThreadMigrationPayload {
            status,
            total_thread_count: 3,
        })
    }

    fn sequence(event: &ServerLifecycleStreamEvent) -> u64 {
        serde_json::to_value(event).unwrap()["sequence"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn sequences_increase_and_same_type_replaces() {
        let events = ServerLifecycleEvents::new();
        let mut stream = events.subscribe();
        let first = events.publish(migration(Status::Running));
        let second = events.publish(migration(Status::Complete));
        assert_eq!((sequence(&first), sequence(&second)), (1, 2));
        let snapshot = events.snapshot();
        assert_eq!(snapshot.sequence, 2);
        assert_eq!(snapshot.events, vec![second.clone()]);
        assert_eq!(stream.try_recv().unwrap(), first);
        assert_eq!(stream.try_recv().unwrap(), second);
        let json = serde_json::to_value(&second).unwrap();
        assert_eq!(json["type"], "legacyThreadMigration");
        assert_eq!(json["version"], 1);
        assert_eq!(json["payload"]["status"], "complete");
    }

    #[tokio::test]
    async fn await_ready_pends_until_a_ready_event() {
        let events = ServerLifecycleEvents::new();
        events.publish(migration(Status::Running));
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(20), events.await_ready());
        assert!(pending.await.is_err());
    }
}
