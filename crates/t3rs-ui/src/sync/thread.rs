//! One thread's stream: a snapshot replaces the thread, later items pass through the
//! projection reducer once each, and data and cursor move together.

use serde_json::Value;

use super::projection::{PartialTimeline, ThreadProjection};
use super::row::{self, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThreadStatus {
    #[default]
    Empty,
    /// Restored from cache: shown, not authoritative.
    Cached,
    Synchronizing,
    Live,
    Deleted,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ThreadStreamItem {
    Synchronized,
    Snapshot {
        sequence: u64,
        projection: Box<ThreadProjection>,
        history_cursor: Option<String>,
        has_more_history: bool,
        latest_local_turn_ordinal: Option<u64>,
    },
    Event {
        sequence: u64,
        event: Value,
    },
    TextDelta {
        sequence: u64,
        delta: Row,
    },
    /// An event kind this client cannot decode. It moves the cursor and nothing else.
    Unknown {
        sequence: u64,
    },
}

impl ThreadStreamItem {
    pub fn from_wire(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let sequence = || object.get("sequence").and_then(Value::as_u64);
        Some(match object.get("kind")?.as_str()? {
            "synchronized" => Self::Synchronized,
            "snapshot" => Self::Snapshot {
                sequence: object.get("snapshotSequence")?.as_u64()?,
                projection: Box::new(
                    ThreadProjection::from_wire(object.get("projection")?)?.restore_snapshot(
                        object
                            .get("turnItemsOmitLocalVisible")
                            .and_then(Value::as_bool)
                            == Some(true),
                    ),
                ),
                history_cursor: row::str_field(object, "historyCursor").map(str::to_owned),
                has_more_history: row::bool_field(object, "hasMoreHistory"),
                latest_local_turn_ordinal: row::u64_field(object, "latestLocalTurnOrdinal"),
            },
            "event" => Self::Event {
                sequence: sequence()?,
                event: object.get("event")?.clone(),
            },
            "text-delta" => Self::TextDelta {
                sequence: sequence()?,
                delta: object.clone(),
            },
            _ => Self::Unknown {
                sequence: sequence()?,
            },
        })
    }
}

/// What the caller must do after feeding the thread one stream item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadFollowUp {
    None,
    /// A delta did not fit its base record: subscribe again for a snapshot.
    Resubscribe,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ThreadState {
    pub projection: Option<ThreadProjection>,
    pub sequence: u64,
    pub status: ThreadStatus,
    /// Set while the snapshot is a window of a longer history.
    pub partial: Option<PartialTimeline>,
    /// Where "Load earlier turns" continues; `None` once the whole thread is loaded.
    pub history_cursor: Option<String>,
    pub error: Option<String>,
}

impl ThreadState {
    pub fn cached(mut projection: ThreadProjection, sequence: u64) -> Self {
        projection.restore_cached_visibility();
        Self {
            projection: Some(projection),
            sequence,
            status: ThreadStatus::Cached,
            ..Self::default()
        }
    }

    pub fn begin_sync(&mut self) {
        if !matches!(self.status, ThreadStatus::Live | ThreadStatus::Deleted) {
            self.status = ThreadStatus::Synchronizing;
        }
        self.error = None;
    }

    pub fn disconnect(&mut self) {
        if self.status != ThreadStatus::Deleted {
            self.status = if self.projection.is_some() {
                ThreadStatus::Cached
            } else {
                ThreadStatus::Empty
            };
        }
    }

    pub fn mark_deleted(&mut self) {
        self.status = ThreadStatus::Deleted;
    }

    pub fn apply(&mut self, item: ThreadStreamItem) -> ThreadFollowUp {
        match item {
            ThreadStreamItem::Snapshot {
                sequence,
                projection,
                history_cursor,
                has_more_history,
                latest_local_turn_ordinal,
            } => {
                // An old scope cannot overwrite a newer cache.
                if self.projection.is_some() && sequence < self.sequence {
                    return ThreadFollowUp::None;
                }
                self.partial =
                    (has_more_history || history_cursor.is_some()).then_some(PartialTimeline {
                        latest_local_turn_ordinal,
                    });
                self.history_cursor = if has_more_history {
                    history_cursor
                } else {
                    None
                };
                self.status = if row::is_nullish(&projection.thread, "deletedAt") {
                    ThreadStatus::Synchronizing
                } else {
                    ThreadStatus::Deleted
                };
                self.projection = Some(*projection);
                self.sequence = sequence;
            }
            ThreadStreamItem::Synchronized => {
                if self.projection.is_some() && self.status != ThreadStatus::Deleted {
                    self.status = ThreadStatus::Live;
                    self.error = None;
                }
            }
            ThreadStreamItem::Unknown { sequence } => {
                if sequence > self.sequence {
                    self.sequence = sequence;
                }
            }
            ThreadStreamItem::TextDelta { sequence, delta } => {
                if sequence <= self.sequence {
                    return ThreadFollowUp::None;
                }
                let Some(projection) = self.projection.as_mut() else {
                    return ThreadFollowUp::Resubscribe;
                };
                if projection.apply_text_delta(&delta, self.partial).is_none() {
                    // The cursor stays put so the retry starts from before this delta.
                    self.status = ThreadStatus::Synchronizing;
                    return ThreadFollowUp::Resubscribe;
                }
                self.sequence = sequence;
            }
            ThreadStreamItem::Event { sequence, event } => {
                if sequence <= self.sequence {
                    return ThreadFollowUp::None;
                }
                let Some(projection) = self.projection.as_mut() else {
                    return ThreadFollowUp::Resubscribe;
                };
                projection.apply_event(&event, self.partial);
                self.sequence = sequence;
                if event.get("type").and_then(Value::as_str) == Some("thread.deleted") {
                    self.status = ThreadStatus::Deleted;
                }
                let ordinal = (event.get("type").and_then(Value::as_str)
                    == Some("turn-item.updated"))
                .then(|| event.get("payload")?.get("ordinal")?.as_u64())
                .flatten();
                if let (Some(partial), Some(ordinal)) = (self.partial.as_mut(), ordinal) {
                    if partial
                        .latest_local_turn_ordinal
                        .is_none_or(|mark| ordinal > mark)
                    {
                        partial.latest_local_turn_ordinal = Some(ordinal);
                    }
                }
            }
        }
        ThreadFollowUp::None
    }
}

/// Idle threads keep their cache this long after the last view closes.
pub const THREAD_IDLE_CACHE_TTL_MS: u64 = 5 * 60 * 1_000;

/// Bounds the detail cache: a thread with no viewer is dropped once its TTL passes, and
/// the least recently released go first when the cache is over `max_idle`.
#[derive(Debug, Clone)]
pub struct ThreadRetention {
    max_idle: usize,
    /// `(thread id, released at)`, oldest first.
    idle: Vec<(String, u64)>,
}

impl ThreadRetention {
    pub fn new(max_idle: usize) -> Self {
        Self {
            max_idle,
            idle: Vec::new(),
        }
    }

    /// A view opened the thread.
    pub fn retain(&mut self, thread_id: &str) {
        self.idle.retain(|(id, _)| id != thread_id);
    }

    /// The last view closed. Returns the threads to drop now.
    pub fn release(&mut self, thread_id: &str, now: u64) -> Vec<String> {
        self.retain(thread_id);
        self.idle.push((thread_id.to_owned(), now));
        let over = self.idle.len().saturating_sub(self.max_idle);
        self.idle.drain(..over).map(|(id, _)| id).collect()
    }

    /// Returns the threads whose TTL has passed.
    pub fn expire(&mut self, now: u64) -> Vec<String> {
        let (expired, kept) = std::mem::take(&mut self.idle)
            .into_iter()
            .partition(|(_, at)| now.saturating_sub(*at) >= THREAD_IDLE_CACHE_TTL_MS);
        self.idle = kept;
        expired.into_iter().map(|(id, _)| id).collect()
    }
}
