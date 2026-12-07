//! Migration 066: restores the settle time of threads that affected client builds settled in
//! dense automatic sweeps, using each thread's last activity before the sweep.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::SqliteConnection;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnState {
    Running,
    Completed,
    Interrupted,
    Error,
}

struct Turn {
    state: TurnState,
    checkpoint: Option<i64>,
}

struct Repair {
    occurred_at: String,
    cutoff: i64,
    activity_at: Option<String>,
    activity_time: i64,
}

/// Epoch milliseconds of a stored timestamp, or `None` when it is not a date.
fn timestamp(value: Option<&str>) -> Option<i64> {
    let value = value?;
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc).timestamp_millis());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, format) {
            return Some(parsed.and_utc().timestamp_millis());
        }
    }
    None
}

fn record_activity(repairs: &mut [Repair], value: Option<&str>) {
    let Some(time) = timestamp(value) else { return };
    for repair in repairs {
        if time <= repair.cutoff && time > repair.activity_time {
            repair.activity_at = value.map(str::to_owned);
            repair.activity_time = time;
        }
    }
}

#[derive(sqlx::FromRow)]
struct EventRow {
    sequence: i64,
    event_type: String,
    occurred_at: String,
    turn_id: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    completed_at: Option<String>,
    role: Option<String>,
    streaming: Option<i64>,
    status: Option<String>,
    session_turn_id: Option<String>,
    session_updated_at: Option<String>,
    checkpoint: Option<i64>,
    turn_count: Option<i64>,
}

// Manual settles have the same shape; only the affected builds' dense sweeps qualify.
const SETTLEMENTS_SQL: &str = "
    WITH
    legacy_settlements AS (
      SELECT
        stream_id AS thread_id,
        occurred_at,
        unixepoch(occurred_at, 'subsec') AS occurred_seconds
      FROM orchestration_events
      WHERE aggregate_kind = 'thread'
        AND event_type = 'thread.settled'
        AND actor_kind = 'client'
        AND application_event_version = 1
        AND json_type(payload_json, '$.settledAt') = 'text'
        AND json_extract(payload_json, '$.settledAt') = occurred_at
        AND json_extract(metadata_json, '$.origin.appVersion') IN ('0.0.35', '0.0.36', '0.0.37', '0.0.38')
        AND julianday(occurred_at) < julianday('2026-09-05T00:00:00.000Z')
    ),
    ordered AS (
      SELECT
        thread_id,
        occurred_at,
        occurred_seconds,
        occurred_seconds - LAG(occurred_seconds) OVER (ORDER BY occurred_seconds, thread_id)
          AS gap_seconds
      FROM legacy_settlements
    ),
    clustered AS (
      SELECT
        thread_id,
        occurred_at,
        occurred_seconds,
        SUM(CASE WHEN gap_seconds IS NULL OR gap_seconds > 30 THEN 1 ELSE 0 END)
          OVER (ORDER BY occurred_seconds, thread_id) AS cluster_id
      FROM ordered
    ),
    burst_clusters AS (
      SELECT
        cluster_id,
        COUNT(DISTINCT thread_id) AS distinct_thread_count,
        MAX(occurred_seconds) - MIN(occurred_seconds) AS span_seconds
      FROM clustered
      GROUP BY cluster_id
    ),
    automatic_settlements AS (
      SELECT clustered.thread_id, clustered.occurred_at
      FROM clustered
      JOIN burst_clusters ON burst_clusters.cluster_id = clustered.cluster_id
      WHERE burst_clusters.distinct_thread_count >= 10
        AND burst_clusters.span_seconds <= 120
    )
    SELECT DISTINCT thread_id, occurred_at FROM automatic_settlements
    ORDER BY thread_id, occurred_at
";

const EVENTS_SQL: &str = "
    SELECT sequence, event_type, occurred_at,
      json_extract(payload_json, '$.turnId') AS turn_id,
      json_extract(payload_json, '$.createdAt') AS created_at,
      json_extract(payload_json, '$.updatedAt') AS updated_at,
      json_extract(payload_json, '$.completedAt') AS completed_at,
      json_extract(payload_json, '$.role') AS role,
      json_extract(payload_json, '$.streaming') AS streaming,
      json_extract(payload_json, '$.session.status') AS status,
      json_extract(payload_json, '$.session.activeTurnId') AS session_turn_id,
      json_extract(payload_json, '$.session.updatedAt') AS session_updated_at,
      json_extract(payload_json, '$.checkpointTurnCount') AS checkpoint,
      json_extract(payload_json, '$.turnCount') AS turn_count
    FROM orchestration_events INDEXED BY idx_orch_events_stream_sequence
    WHERE aggregate_kind = 'thread' AND stream_id = ?1
      AND application_event_version = 1 AND sequence > ?2
      AND event_type IN (
        'thread.created', 'thread.turn-start-requested', 'thread.session-set',
        'thread.message-sent', 'thread.turn-interrupt-requested',
        'thread.turn-diff-completed', 'thread.reverted'
      )
    ORDER BY sequence LIMIT ?3
";

/// Open turns are tracked from retained V1 events (063 dropped `projection_turns`) so an idle
/// session stopping cannot masquerade as a turn finishing.
#[derive(Default)]
struct TurnTracker {
    turns: HashMap<String, Turn>,
    // Insertion-ordered so activity is recorded in the order turns started running.
    running: Vec<String>,
    active_turn_id: Option<String>,
}

impl TurnTracker {
    fn mark_running(&mut self, id: &str) {
        if !self.running.iter().any(|running| running == id) {
            self.running.push(id.to_owned());
        }
    }

    fn unmark_running(&mut self, id: &str) {
        self.running.retain(|running| running != id);
    }

    fn apply(&mut self, event: &EventRow, repairs: &mut [Repair]) {
        let turn_id = event.turn_id.as_deref();
        let turn_state = turn_id
            .and_then(|id| self.turns.get(id))
            .map(|turn| turn.state);
        let turn_checkpoint = turn_id
            .and_then(|id| self.turns.get(id))
            .and_then(|t| t.checkpoint);
        match event.event_type.as_str() {
            "thread.created" => {
                self.turns.clear();
                self.running.clear();
                self.active_turn_id = None;
            }
            "thread.turn-start-requested" => record_activity(repairs, event.created_at.as_deref()),
            "thread.session-set" => {
                let status = event.status.as_deref();
                self.active_turn_id = if status == Some("running") {
                    event.session_turn_id.clone()
                } else {
                    None
                };
                let ended_at = if timestamp(event.session_updated_at.as_deref()).is_some() {
                    event.session_updated_at.as_deref()
                } else {
                    Some(event.occurred_at.as_str())
                };
                if let Some(active) = self.active_turn_id.clone() {
                    let superseded: Vec<String> = self
                        .running
                        .iter()
                        .filter(|id| **id != active)
                        .cloned()
                        .collect();
                    for id in superseded {
                        if let Some(turn) = self.turns.get_mut(&id) {
                            turn.state = TurnState::Completed;
                        }
                        self.unmark_running(&id);
                        record_activity(repairs, ended_at);
                    }
                    match self.turns.get_mut(&active) {
                        None => {
                            self.turns.insert(
                                active.clone(),
                                Turn {
                                    state: TurnState::Running,
                                    checkpoint: None,
                                },
                            );
                            self.mark_running(&active);
                            record_activity(repairs, Some(&event.occurred_at));
                        }
                        Some(turn) if turn.state == TurnState::Interrupted => {
                            turn.state = TurnState::Running;
                            self.mark_running(&active);
                        }
                        Some(_) => {}
                    }
                } else if matches!(
                    status,
                    Some("idle" | "ready" | "error" | "interrupted" | "stopped")
                ) {
                    let next = match status {
                        Some("error") => TurnState::Error,
                        Some("interrupted" | "stopped") => TurnState::Interrupted,
                        _ => TurnState::Completed,
                    };
                    for id in std::mem::take(&mut self.running) {
                        if let Some(turn) = self.turns.get_mut(&id) {
                            turn.state = next;
                        }
                        record_activity(repairs, ended_at);
                    }
                }
            }
            "thread.message-sent" => {
                let (Some("assistant"), Some(id)) = (event.role.as_deref(), turn_id) else {
                    return;
                };
                record_activity(repairs, event.created_at.as_deref());
                if event.streaming == Some(0) && self.active_turn_id.as_deref() != Some(id) {
                    if turn_state.is_none() || turn_state == Some(TurnState::Running) {
                        record_activity(repairs, event.updated_at.as_deref());
                    }
                    match self.turns.get_mut(id) {
                        None => {
                            self.turns.insert(
                                id.to_owned(),
                                Turn {
                                    state: TurnState::Completed,
                                    checkpoint: None,
                                },
                            );
                        }
                        Some(turn) if turn.state == TurnState::Running => {
                            turn.state = TurnState::Completed;
                        }
                        Some(_) => {}
                    }
                    self.unmark_running(id);
                } else if turn_state.is_none() {
                    self.turns.insert(
                        id.to_owned(),
                        Turn {
                            state: TurnState::Running,
                            checkpoint: None,
                        },
                    );
                    self.mark_running(id);
                }
            }
            "thread.turn-interrupt-requested" => {
                let Some(id) = turn_id else { return };
                record_activity(repairs, event.created_at.as_deref());
                self.turns.insert(
                    id.to_owned(),
                    Turn {
                        state: TurnState::Interrupted,
                        checkpoint: turn_checkpoint,
                    },
                );
                self.unmark_running(id);
            }
            "thread.turn-diff-completed" => {
                let Some(id) = turn_id else { return };
                record_activity(repairs, event.completed_at.as_deref());
                let state = if self.active_turn_id.as_deref() == Some(id) {
                    turn_state.unwrap_or(TurnState::Running)
                } else if turn_state == Some(TurnState::Interrupted) {
                    TurnState::Interrupted
                } else {
                    TurnState::Completed
                };
                self.turns.insert(
                    id.to_owned(),
                    Turn {
                        state,
                        checkpoint: event.checkpoint,
                    },
                );
                if state == TurnState::Running {
                    self.mark_running(id);
                } else {
                    self.unmark_running(id);
                }
            }
            "thread.reverted" => {
                let turn_count = event.turn_count.unwrap_or(0);
                let removed: HashSet<String> = self
                    .turns
                    .iter()
                    .filter(|(_, turn)| turn.checkpoint.is_none_or(|value| value > turn_count))
                    .map(|(id, _)| id.clone())
                    .collect();
                self.turns.retain(|id, _| !removed.contains(id));
                self.running.retain(|id| !removed.contains(id));
            }
            _ => {}
        }
    }
}

pub(super) async fn m066(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    let settlements: Vec<(String, String)> = sqlx::query_as(SETTLEMENTS_SQL)
        .fetch_all(&mut *conn)
        .await?;
    let mut by_thread: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (thread_id, occurred_at) in settlements {
        by_thread.entry(thread_id).or_default().push(occurred_at);
    }

    for (thread_id, sweeps) in by_thread {
        let mut repairs: Vec<Repair> = sweeps
            .into_iter()
            .map(|occurred_at| Repair {
                cutoff: timestamp(Some(&occurred_at)).unwrap_or(i64::MIN),
                occurred_at,
                activity_at: None,
                activity_time: i64::MIN,
            })
            .collect();

        for index in 0..repairs.len() {
            let message: Option<String> = sqlx::query_scalar(
                "SELECT created_at FROM projection_thread_messages
                 WHERE thread_id = ?1 AND role = 'user'
                   AND julianday(created_at) <= julianday(?2)
                 ORDER BY julianday(created_at) DESC LIMIT 1",
            )
            .bind(&thread_id)
            .bind(&repairs[index].occurred_at)
            .fetch_optional(&mut *conn)
            .await?;
            record_activity(&mut repairs, message.as_deref());
        }

        let mut tracker = TurnTracker::default();
        let mut after_sequence = 0_i64;
        const PAGE_SIZE: i64 = 500;
        loop {
            let events: Vec<EventRow> = sqlx::query_as(EVENTS_SQL)
                .bind(&thread_id)
                .bind(after_sequence)
                .bind(PAGE_SIZE)
                .fetch_all(&mut *conn)
                .await?;
            for event in &events {
                tracker.apply(event, &mut repairs);
            }
            if (events.len() as i64) < PAGE_SIZE {
                break;
            }
            after_sequence = events.last().map_or(after_sequence, |event| event.sequence);
        }

        for repair in &repairs {
            sqlx::query(
                "UPDATE projection_threads
                 SET settled_at = COALESCE(?1, created_at)
                 WHERE thread_id = ?2 AND settled_override = 'settled' AND settled_at = ?3",
            )
            .bind(&repair.activity_at)
            .bind(&thread_id)
            .bind(&repair.occurred_at)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json = json_set(payload_json, '$.settledAt',
                   COALESCE(?1, json_extract(payload_json, '$.createdAt')))
                 WHERE thread_id = ?2
                   AND json_extract(payload_json, '$.settledOverride') = 'settled'
                   AND json_extract(payload_json, '$.settledAt') = ?3",
            )
            .bind(&repair.activity_at)
            .bind(&thread_id)
            .bind(&repair.occurred_at)
            .execute(&mut *conn)
            .await?;
            // V2 snapshots must retain the repair after a rebuild; V1 history stays immutable.
            sqlx::query(
                "UPDATE orchestration_events
                 SET payload_json = json_set(payload_json, '$.settledAt',
                   COALESCE(?1, json_extract(payload_json, '$.createdAt'),
                     json_extract(payload_json, '$.settledAt')))
                 WHERE aggregate_kind = 'thread' AND stream_id = ?2
                   AND application_event_version = 2
                   AND json_extract(payload_json, '$.settledOverride') = 'settled'
                   AND json_extract(payload_json, '$.settledAt') = ?3",
            )
            .bind(&repair.activity_at)
            .bind(&thread_id)
            .bind(&repair.occurred_at)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}
