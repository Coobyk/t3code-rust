//! The shared application event log (`orchestration_events`).
//!
//! One table carries project events and V2 thread events under a single global, gap-free
//! `sequence`. Appends happen inside the caller's transaction; [`EventStore::publish_committed`]
//! must be called only after that transaction commits, in sequence order.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::sqlite::SqliteArguments;
use sqlx::{Arguments, SqliteConnection};
use t3rs_contracts::{
    ApplicationProjectEvent, OrchestrationV2DomainEvent, OrchestrationV2StoredEvent,
};
use tokio::sync::broadcast;

use crate::error::{StoreError, StoreResult};

/// Projection metadata rows: events at or below the pruned-through sequence may be gone.
pub const EVENT_LOG_PRUNED_THROUGH: &str = "event-log-pruned-through";
pub const EVENT_LOG_PRUNE_MARK: &str = "event-log-prune-mark";

const READ_PAGE_SIZE: u64 = 500;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_PROMPT_HINTS: usize = 4096;
const LIVE_EVENT_CAPACITY: usize = 4096;
const PROJECT_EVENT_TYPES: [&str; 3] =
    ["project.created", "project.meta-updated", "project.deleted"];
const EVENT_METADATA_KEYS: [&str; 5] = [
    "runId",
    "nodeId",
    "driver",
    "providerInstanceId",
    "rawEventId",
];

/// An event of either aggregate, as stored and as sent to clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ApplicationStoredEvent {
    Project(ApplicationProjectEvent),
    Agent(OrchestrationV2StoredEvent),
}

impl ApplicationStoredEvent {
    pub fn sequence(&self) -> u64 {
        match self {
            Self::Agent(stored) => stored.sequence,
            Self::Project(event) => project_event_sequence(event),
        }
    }
}

fn project_event_sequence(event: &ApplicationProjectEvent) -> u64 {
    match event {
        ApplicationProjectEvent::ProjectCreated(event) => event.sequence,
        ApplicationProjectEvent::ProjectMetaUpdated(event) => event.sequence,
        ApplicationProjectEvent::ProjectDeleted(event) => event.sequence,
    }
}

/// Filters for [`EventStore::read_agent_events`].
#[derive(Debug, Clone, Default)]
pub struct ReadAgentEvents<'a> {
    pub after_sequence: u64,
    pub through_sequence: Option<u64>,
    pub thread_id: Option<&'a str>,
    pub command_id: Option<&'a str>,
    pub event_type: Option<&'a str>,
    pub limit: Option<u64>,
    /// Log and drop rows whose event type this build does not know, instead of failing. Only
    /// client replay may opt in.
    pub skip_unknown_event_types: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentReplayStats {
    pub event_count: u64,
    pub raw_payload_bytes: u64,
    pub has_create_event: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayStats {
    pub event_count: u64,
    pub raw_payload_bytes: u64,
}

#[derive(sqlx::FromRow)]
struct EventRow {
    sequence: i64,
    event_id: String,
    command_id: Option<String>,
    aggregate_kind: String,
    stream_id: String,
    event_type: String,
    occurred_at: String,
    payload_json: String,
    metadata_json: String,
    causation_event_id: Option<String>,
    correlation_id: Option<String>,
}

// Rows that stored a prompt reference read back with the anchor row's prompt in place.
const RESTORED_PAYLOAD_JSON: &str = "CASE
    WHEN orchestration_events.event_type IN ('subagent.updated', 'turn-item.updated')
      AND json_type(orchestration_events.payload_json, '$.promptSequence') = 'integer'
    THEN json_set(
      json_remove(orchestration_events.payload_json, '$.promptSequence'),
      '$.prompt',
      (SELECT json_extract(anchor.payload_json, '$.prompt')
       FROM orchestration_events AS anchor
       WHERE anchor.sequence = json_extract(orchestration_events.payload_json, '$.promptSequence'))
    )
    ELSE orchestration_events.payload_json
  END";

struct RowQuery<'a> {
    after_sequence: u64,
    through_sequence: Option<u64>,
    thread_id: Option<&'a str>,
    command_id: Option<&'a str>,
    event_type: Option<&'a str>,
    only_agent_events: bool,
    limit: u64,
}

fn sql_failure(operation: &'static str) -> impl FnOnce(sqlx::Error) -> StoreError {
    crate::error::sql_error(operation)
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value.min(MAX_SAFE_INTEGER)).unwrap_or(i64::MAX)
}

async fn read_rows(
    conn: &mut SqliteConnection,
    query: &RowQuery<'_>,
) -> Result<Vec<EventRow>, sqlx::Error> {
    // Otherwise the sequence index wins and command lookups scan every V2 event.
    let index = if query.command_id.is_some() {
        "INDEXED BY idx_orch_events_command_id"
    } else if query.only_agent_events {
        ""
    } else {
        "INDEXED BY idx_orchestration_events_application_high_water"
    };
    let aggregate = if query.only_agent_events {
        "application_event_version = 2 AND aggregate_kind = 'thread'"
    } else {
        "aggregate_kind = 'project' OR (application_event_version = 2 AND aggregate_kind = 'thread')"
    };
    let mut sql = format!(
        "SELECT sequence, event_id, command_id, aggregate_kind, stream_id, event_type, occurred_at,
           {RESTORED_PAYLOAD_JSON} AS payload_json, metadata_json, causation_event_id,
           correlation_id
         FROM orchestration_events {index}
         WHERE sequence > ? AND sequence <= ? AND ({aggregate})"
    );
    let mut arguments = SqliteArguments::default();
    let add =
        |value: sqlx::Result<(), sqlx::error::BoxDynError>| value.map_err(sqlx::Error::Encode);
    add(arguments.add(to_i64(query.after_sequence)))?;
    add(arguments.add(to_i64(query.through_sequence.unwrap_or(MAX_SAFE_INTEGER))))?;
    for (column, value) in [
        ("stream_id", query.thread_id),
        ("command_id", query.command_id),
        ("event_type", query.event_type),
    ] {
        if let Some(value) = value {
            sql.push_str(&format!(" AND {column} = ?"));
            add(arguments.add(value.to_owned()))?;
        }
    }
    sql.push_str(" ORDER BY sequence ASC LIMIT ?");
    add(arguments.add(to_i64(query.limit)))?;
    sqlx::query_as_with(&sql, arguments)
        .fetch_all(&mut *conn)
        .await
}

fn parse_json(text: &str, operation: &'static str) -> StoreResult<Value> {
    serde_json::from_str(text).map_err(|error| StoreError::decode_json(operation, &error))
}

fn decode_value<T: serde::de::DeserializeOwned>(
    value: Value,
    operation: &'static str,
) -> StoreResult<T> {
    serde_json::from_value(value).map_err(|error| StoreError::decode_json(operation, &error))
}

fn row_sequence(row: &EventRow, operation: &'static str) -> StoreResult<u64> {
    u64::try_from(row.sequence).map_err(|_| StoreError::decode(operation, "negative sequence"))
}

fn row_to_agent_event(
    row: EventRow,
    operation: &'static str,
) -> StoreResult<OrchestrationV2StoredEvent> {
    let sequence = row_sequence(&row, operation)?;
    let payload = parse_json(&row.payload_json, operation)?;
    let metadata = parse_json(&row.metadata_json, operation)?;
    let mut event = Map::new();
    event.insert("id".into(), Value::String(row.event_id));
    event.insert("threadId".into(), Value::String(row.stream_id));
    event.insert("type".into(), Value::String(row.event_type));
    event.insert("occurredAt".into(), Value::String(row.occurred_at));
    event.insert("payload".into(), payload);
    if let Value::Object(metadata) = metadata {
        for key in EVENT_METADATA_KEYS {
            if let Some(value) = metadata.get(key) {
                event.insert(key.into(), value.clone());
            }
        }
    }
    let event: OrchestrationV2DomainEvent = decode_value(Value::Object(event), operation)?;
    let command_id = match row.command_id {
        Some(id) => Some(decode_value(Value::String(id), operation)?),
        None => None,
    };
    Ok(OrchestrationV2StoredEvent {
        sequence,
        command_id,
        event,
    })
}

fn row_to_project_event(
    row: EventRow,
    operation: &'static str,
) -> StoreResult<ApplicationProjectEvent> {
    let sequence = row_sequence(&row, operation)?;
    decode_value(
        json!({
            "sequence": sequence,
            "eventId": row.event_id,
            "type": row.event_type,
            "aggregateKind": row.aggregate_kind,
            "aggregateId": row.stream_id,
            "occurredAt": row.occurred_at,
            "commandId": row.command_id,
            "causationEventId": row.causation_event_id,
            "correlationId": row.correlation_id,
            "payload": parse_json(&row.payload_json, operation)?,
            "metadata": parse_json(&row.metadata_json, operation)?,
        }),
        operation,
    )
}

fn row_to_application_event(
    row: EventRow,
    operation: &'static str,
) -> StoreResult<ApplicationStoredEvent> {
    if row.aggregate_kind == "project" {
        row_to_project_event(row, operation).map(ApplicationStoredEvent::Project)
    } else {
        row_to_agent_event(row, operation).map(ApplicationStoredEvent::Agent)
    }
}

fn keep_known_event_type(row: &EventRow) -> bool {
    let known = if row.aggregate_kind == "project" {
        PROJECT_EVENT_TYPES.contains(&row.event_type.as_str())
    } else {
        OrchestrationV2DomainEvent::KNOWN_TAGS.contains(&row.event_type.as_str())
    };
    if !known {
        tracing::warn!(
            aggregate_kind = %row.aggregate_kind,
            sequence = row.sequence,
            event_type_length = row.event_type.len(),
            "Skipping an application event row with an unknown event type"
        );
    }
    known
}

fn infer_actor_kind(command_id: Option<&str>, metadata: &Value) -> &'static str {
    if command_id.is_some_and(|id| id.starts_with("provider:")) {
        return "provider";
    }
    if command_id.is_some_and(|id| id.starts_with("server:")) {
        return "server";
    }
    let present = |key: &str| metadata.get(key).is_some_and(|value| !value.is_null());
    if present("providerTurnId") || present("providerItemId") || present("adapterKey") {
        return "provider";
    }
    if command_id.is_none() {
        return "server";
    }
    "client"
}

/// Recency-ordered prompt anchors: the sequence of the row that last stored a subagent's full
/// prompt, so repeated progress events store a reference instead of the prompt again.
#[derive(Default)]
struct PromptHints {
    by_key: HashMap<String, (u64, i64)>,
    by_age: BTreeMap<u64, String>,
    next_age: u64,
}

impl PromptHints {
    fn get(&self, key: &str) -> Option<i64> {
        self.by_key.get(key).map(|(_, sequence)| *sequence)
    }

    fn set(&mut self, key: String, sequence: i64) {
        if let Some((age, _)) = self.by_key.remove(&key) {
            self.by_age.remove(&age);
        }
        let age = self.next_age;
        self.next_age += 1;
        self.by_age.insert(age, key.clone());
        self.by_key.insert(key, (age, sequence));
        if self.by_key.len() > MAX_PROMPT_HINTS {
            if let Some((_, oldest)) = self.by_age.pop_first() {
                self.by_key.remove(&oldest);
            }
        }
    }
}

/// Append, read and publish over the shared event log.
pub struct EventStore {
    prompt_hints: Mutex<PromptHints>,
    committed: broadcast::Sender<ApplicationStoredEvent>,
}

impl Default for EventStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EventStore {
    pub fn new() -> Self {
        let (committed, _) = broadcast::channel(LIVE_EVENT_CAPACITY);
        Self {
            prompt_hints: Mutex::new(PromptHints::default()),
            committed,
        }
    }

    fn hints(&self) -> std::sync::MutexGuard<'_, PromptHints> {
        self.prompt_hints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Appends a project event; the `sequence` on the input is ignored and assigned by the log.
    pub async fn append_project_event(
        &self,
        conn: &mut SqliteConnection,
        event: &ApplicationProjectEvent,
    ) -> StoreResult<ApplicationProjectEvent> {
        const INSERT: &str = "OrchestrationEventStore.appendProjectEvent:insert";
        const DECODE: &str = "OrchestrationEventStore.appendProjectEvent:decode";
        let encoded =
            serde_json::to_value(event).map_err(|error| StoreError::decode_json(DECODE, &error))?;
        let text = |key: &str| encoded.get(key).and_then(Value::as_str).map(str::to_owned);
        let required = |key: &'static str| text(key).ok_or_else(|| StoreError::decode(DECODE, key));
        let command_id = text("commandId");
        let metadata = encoded
            .get("metadata")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let stream_id = required("aggregateId")?;
        let row: EventRow = sqlx::query_as(
            "INSERT INTO orchestration_events (
               event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at,
               command_id, causation_event_id, correlation_id, actor_kind, payload_json,
               metadata_json, application_event_version
             )
             VALUES (
               ?1, 'project', ?2,
               COALESCE(
                 (SELECT stream_version + 1 FROM orchestration_events
                  WHERE aggregate_kind = 'project' AND stream_id = ?2
                  ORDER BY stream_version DESC LIMIT 1),
                 0
               ),
               ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 2
             )
             RETURNING sequence, event_id, command_id, aggregate_kind, stream_id, event_type,
               occurred_at, payload_json, metadata_json, causation_event_id, correlation_id",
        )
        .bind(required("eventId")?)
        .bind(stream_id)
        .bind(required("type")?)
        .bind(required("occurredAt")?)
        .bind(&command_id)
        .bind(text("causationEventId"))
        .bind(text("correlationId"))
        .bind(infer_actor_kind(command_id.as_deref(), &metadata))
        .bind(
            encoded
                .get("payload")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string(),
        )
        .bind(metadata.to_string())
        .fetch_one(&mut *conn)
        .await
        .map_err(sql_failure(INSERT))?;
        row_to_project_event(row, DECODE)
    }

    /// Appends thread events in order, each at the next version of its thread stream.
    pub async fn append_agent_events(
        &self,
        conn: &mut SqliteConnection,
        command_id: Option<&str>,
        events: &[OrchestrationV2DomainEvent],
    ) -> StoreResult<Vec<OrchestrationV2StoredEvent>> {
        const INSERT: &str = "OrchestrationEventStore.appendAgentEvents:insert";
        const DECODE: &str = "OrchestrationEventStore.appendAgentEvents:decode";
        let stored_command_id = match command_id {
            Some(id) => Some(decode_value(Value::String(id.to_owned()), DECODE)?),
            None => None,
        };
        let mut stored = Vec::with_capacity(events.len());
        for event in events {
            let encoded = serde_json::to_value(event)
                .map_err(|error| StoreError::decode_json(DECODE, &error))?;
            let field = |key: &'static str| {
                encoded
                    .get(key)
                    .and_then(Value::as_str)
                    .ok_or_else(|| StoreError::decode(DECODE, key))
            };
            let event_type = field("type")?;
            let payload = encoded.get("payload").cloned().unwrap_or(Value::Null);
            let is_subagent = event_type == "subagent.updated"
                || (event_type == "turn-item.updated"
                    && payload.get("type").and_then(Value::as_str) == Some("subagent"));
            let subagent_id = payload
                .get("id")
                .and_then(Value::as_str)
                .filter(|_| is_subagent);
            let prompt_key = subagent_id.map(|id| format!("{event_type}:{id}"));
            let hint = prompt_key.as_deref().and_then(|key| self.hints().get(key));
            let prompt = payload
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut metadata = Map::new();
            for key in EVENT_METADATA_KEYS {
                if let Some(value) = encoded.get(key).filter(|value| !value.is_null()) {
                    metadata.insert(key.into(), value.clone());
                }
            }
            let actor_kind = if metadata.contains_key("rawEventId") {
                "provider"
            } else {
                "server"
            };
            // Deduplicate repeated progress prompts via anchor rows; pruning keeps anchors that
            // retained rows reference.
            let stored_payload = if hint.is_some() {
                "CASE WHEN EXISTS (
                   SELECT 1 FROM orchestration_events
                   WHERE sequence = ?8
                     AND json_type(payload_json, '$.promptSequence') IS NULL
                     AND json_extract(payload_json, '$.prompt') = ?9
                 ) THEN json_set(?6, '$.prompt', '', '$.promptSequence', CAST(?8 AS INTEGER))
                 ELSE ?6 END"
            } else {
                "?6"
            };
            let sql = format!(
                "INSERT INTO orchestration_events (
                   event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at,
                   command_id, causation_event_id, correlation_id, actor_kind, payload_json,
                   metadata_json, application_event_version
                 )
                 VALUES (
                   ?1, 'thread', ?2,
                   COALESCE(
                     (SELECT MAX(stream_version) + 1 FROM orchestration_events
                      WHERE aggregate_kind = 'thread' AND stream_id = ?2),
                     0
                   ),
                   ?3, ?4, ?5, NULL, ?5, ?10, {stored_payload}, ?7, 2
                 )
                 RETURNING sequence, json_type(payload_json, '$.promptSequence') IS NULL"
            );
            let (sequence, stores_full_prompt): (i64, bool) = sqlx::query_as(&sql)
                .bind(field("id")?)
                .bind(field("threadId")?)
                .bind(event_type)
                .bind(field("occurredAt")?)
                .bind(command_id)
                .bind(payload.to_string())
                .bind(Value::Object(metadata).to_string())
                .bind(hint)
                .bind(prompt)
                .bind(actor_kind)
                .fetch_one(&mut *conn)
                .await
                .map_err(sql_failure(INSERT))?;
            if let Some(key) = prompt_key {
                let anchor = match hint {
                    Some(hint) if !stores_full_prompt => hint,
                    _ => sequence,
                };
                self.hints().set(key, anchor);
            }
            stored.push(OrchestrationV2StoredEvent {
                sequence: u64::try_from(sequence)
                    .map_err(|_| StoreError::decode(DECODE, "negative sequence"))?,
                command_id: stored_command_id.clone(),
                event: event.clone(),
            });
        }
        Ok(stored)
    }

    /// Reads thread events in sequence order, paging through the log 500 rows at a time. The
    /// whole result is collected: bound it with `limit` or `through_sequence` when the range is
    /// not known to be small.
    pub async fn read_agent_events(
        &self,
        conn: &mut SqliteConnection,
        input: &ReadAgentEvents<'_>,
    ) -> StoreResult<Vec<OrchestrationV2StoredEvent>> {
        const QUERY: &str = "OrchestrationEventStore.readAgentEvents:query";
        const DECODE: &str = "OrchestrationEventStore.readAgentEvents:decode";
        let mut remaining = input.limit.unwrap_or(MAX_SAFE_INTEGER);
        let mut cursor = input.after_sequence;
        let mut events = Vec::new();
        while remaining > 0 {
            let page_limit = remaining.min(READ_PAGE_SIZE);
            let rows = read_rows(
                conn,
                &RowQuery {
                    after_sequence: cursor,
                    through_sequence: input.through_sequence,
                    thread_id: input.thread_id,
                    command_id: input.command_id,
                    event_type: input.event_type,
                    only_agent_events: true,
                    limit: page_limit,
                },
            )
            .await
            .map_err(sql_failure(QUERY))?;
            let count = rows.len() as u64;
            let last = rows.last().map(|row| row.sequence.max(0) as u64);
            for row in rows {
                if input.skip_unknown_event_types && !keep_known_event_type(&row) {
                    continue;
                }
                events.push(row_to_agent_event(row, DECODE)?);
            }
            remaining = remaining.saturating_sub(count);
            match last {
                Some(last)
                    if count == page_limit
                        && input.through_sequence.is_none_or(|through| last < through) =>
                {
                    cursor = last;
                }
                _ => break,
            }
        }
        Ok(events)
    }

    /// Events recorded for one command, for replaying an accepted receipt.
    pub async fn read_by_command_id(
        &self,
        conn: &mut SqliteConnection,
        command_id: &str,
    ) -> StoreResult<Vec<OrchestrationV2StoredEvent>> {
        let input = ReadAgentEvents {
            command_id: Some(command_id),
            ..Default::default()
        };
        self.read_agent_events(conn, &input).await
    }

    /// One page (at most 500 events) of project and thread events after `after_sequence`.
    /// Returns the events and the cursor for the next page, `None` once the range is exhausted.
    /// The cursor advances over raw rows, so even a full page of unknown types cannot end replay
    /// early.
    pub async fn read_application_events_page(
        &self,
        conn: &mut SqliteConnection,
        after_sequence: u64,
        through_sequence: u64,
        skip_unknown_event_types: bool,
    ) -> StoreResult<(Vec<ApplicationStoredEvent>, Option<u64>)> {
        const QUERY: &str = "OrchestrationEventStore.readApplicationEvents:query";
        const DECODE: &str = "OrchestrationEventStore.readApplicationEvents:decode";
        let rows = read_rows(
            conn,
            &RowQuery {
                after_sequence,
                through_sequence: Some(through_sequence),
                thread_id: None,
                command_id: None,
                event_type: None,
                only_agent_events: false,
                limit: READ_PAGE_SIZE,
            },
        )
        .await
        .map_err(sql_failure(QUERY))?;
        let count = rows.len() as u64;
        let last = rows.last().map(|row| row.sequence.max(0) as u64);
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            if skip_unknown_event_types && !keep_known_event_type(&row) {
                continue;
            }
            events.push(row_to_application_event(row, DECODE)?);
        }
        let next = last.filter(|last| count == READ_PAGE_SIZE && *last < through_sequence);
        Ok((events, next))
    }

    /// Every project and thread event in `(after_sequence, through_sequence]`.
    pub async fn read_application_events(
        &self,
        conn: &mut SqliteConnection,
        after_sequence: u64,
        through_sequence: u64,
        skip_unknown_event_types: bool,
    ) -> StoreResult<Vec<ApplicationStoredEvent>> {
        let mut events = Vec::new();
        let mut cursor = Some(after_sequence);
        while let Some(after) = cursor {
            let (page, next) = self
                .read_application_events_page(
                    conn,
                    after,
                    through_sequence,
                    skip_unknown_event_types,
                )
                .await?;
            events.extend(page);
            cursor = next;
        }
        Ok(events)
    }

    pub async fn agent_replay_stats(
        &self,
        conn: &mut SqliteConnection,
        thread_id: &str,
        after_sequence: u64,
        through_sequence: u64,
        max_events: u64,
    ) -> StoreResult<AgentReplayStats> {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(payload_bytes), 0),
               COALESCE(MAX(event_type = 'thread.created'), 0)
             FROM (
               SELECT octet_length({RESTORED_PAYLOAD_JSON}) AS payload_bytes, event_type
               FROM orchestration_events INDEXED BY idx_orchestration_events_agent_stream_sequence
               WHERE aggregate_kind = 'thread'
                 AND stream_id = ?1
                 AND application_event_version = 2
                 AND sequence > ?2
                 AND sequence <= ?3
               ORDER BY sequence ASC
               LIMIT ?4
             )"
        );
        let (count, bytes, created): (i64, i64, i64) = sqlx::query_as(&sql)
            .bind(thread_id)
            .bind(to_i64(after_sequence))
            .bind(to_i64(through_sequence))
            .bind(to_i64(max_events.saturating_add(1)))
            .fetch_one(&mut *conn)
            .await
            .map_err(sql_failure(
                "OrchestrationEventStore.getAgentReplayStats:query",
            ))?;
        Ok(AgentReplayStats {
            event_count: count.max(0) as u64,
            raw_payload_bytes: bytes.max(0) as u64,
            has_create_event: created != 0,
        })
    }

    pub async fn replay_stats(
        &self,
        conn: &mut SqliteConnection,
        after_sequence: u64,
        through_sequence: u64,
    ) -> StoreResult<ReplayStats> {
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(octet_length({RESTORED_PAYLOAD_JSON})), 0)
             FROM orchestration_events INDEXED BY idx_orchestration_events_application_high_water
             WHERE sequence > ?1
               AND sequence <= ?2
               AND (
                 aggregate_kind = 'project'
                 OR (application_event_version = 2 AND aggregate_kind = 'thread')
               )"
        );
        let (count, bytes): (i64, i64) = sqlx::query_as(&sql)
            .bind(to_i64(after_sequence))
            .bind(to_i64(through_sequence))
            .fetch_one(&mut *conn)
            .await
            .map_err(sql_failure("OrchestrationEventStore.getReplayStats:query"))?;
        Ok(ReplayStats {
            event_count: count.max(0) as u64,
            raw_payload_bytes: bytes.max(0) as u64,
        })
    }

    /// The last thread-event sequence, for one thread or across all of them; 0 when none.
    pub async fn latest_agent_sequence(
        &self,
        conn: &mut SqliteConnection,
        thread_id: Option<&str>,
    ) -> StoreResult<u64> {
        const QUERY: &str = "OrchestrationEventStore.latestAgentSequence:query";
        let sequence: Option<i64> = match thread_id {
            // The planner can otherwise pick the covering stream index and scan every agent event.
            None => {
                sqlx::query_scalar(
                    "SELECT MAX(sequence) FROM orchestration_events
                 INDEXED BY idx_orchestration_events_application_sequence
                 WHERE application_event_version = 2 AND aggregate_kind = 'thread'",
                )
                .fetch_one(&mut *conn)
                .await
            }
            Some(thread_id) => {
                sqlx::query_scalar(
                    "SELECT MAX(sequence) FROM orchestration_events
                 INDEXED BY idx_orchestration_events_agent_stream_sequence
                 WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                   AND stream_id = ?1",
                )
                .bind(thread_id)
                .fetch_one(&mut *conn)
                .await
            }
        }
        .map_err(sql_failure(QUERY))?;
        Ok(sequence.unwrap_or(0).max(0) as u64)
    }

    /// The last sequence of any project or thread event; 0 when none.
    pub async fn latest_application_sequence(
        &self,
        conn: &mut SqliteConnection,
    ) -> StoreResult<u64> {
        // The OR planner otherwise scans every V2 event instead of seeking the final sequence.
        let sequence: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(sequence)
             FROM orchestration_events INDEXED BY idx_orchestration_events_application_high_water
             WHERE aggregate_kind = 'project'
               OR (application_event_version = 2 AND aggregate_kind = 'thread')",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(sql_failure(
            "OrchestrationEventStore.latestApplicationSequence:query",
        ))?;
        Ok(sequence.unwrap_or(0).max(0) as u64)
    }

    /// Replay from a cursor below this misses pruned events; resync from a snapshot instead.
    pub async fn pruned_through_sequence(&self, conn: &mut SqliteConnection) -> StoreResult<u64> {
        let sequence: Option<i64> = sqlx::query_scalar(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
             WHERE projection_name = ?1",
        )
        .bind(EVENT_LOG_PRUNED_THROUGH)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_failure(
            "OrchestrationEventStore.prunedThroughSequence:query",
        ))?;
        Ok(sequence.unwrap_or(0).max(0) as u64)
    }

    /// Publishes committed events to live subscribers. Call only after the surrounding
    /// event/projection transaction commits, and in sequence order.
    pub fn publish_committed(&self, events: &[ApplicationStoredEvent]) {
        for event in events {
            // No subscriber is not a failure: replay covers whoever connects later.
            let _ = self.committed.send(event.clone());
        }
    }

    /// Live committed events. A subscriber that falls more than the channel capacity behind
    /// receives `Lagged` and must replay from its cursor.
    pub fn subscribe(&self) -> broadcast::Receiver<ApplicationStoredEvent> {
        self.committed.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::Database;

    async fn insert_raw(
        conn: &mut SqliteConnection,
        id: &str,
        thread: &str,
        event_type: &str,
        payload: Value,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO orchestration_events (
               event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at,
               command_id, causation_event_id, correlation_id, actor_kind, payload_json,
               metadata_json, application_event_version
             ) VALUES (?1, 'thread', ?2,
               COALESCE((SELECT MAX(stream_version) + 1 FROM orchestration_events
                         WHERE aggregate_kind = 'thread' AND stream_id = ?2), 0),
               ?3, '2026-01-01T00:00:00.000Z', 'cmd-1', NULL, 'cmd-1', 'server', ?4, '{}', 2)
             RETURNING sequence",
        )
        .bind(id)
        .bind(thread)
        .bind(event_type)
        .bind(payload.to_string())
        .fetch_one(conn)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn sequences_are_global_and_latest_sequence_is_per_thread() {
        let db = Database::open_memory().await.unwrap();
        let store = EventStore::new();
        let mut conn = db.writer().await;
        assert_eq!(
            store.latest_application_sequence(&mut conn).await.unwrap(),
            0
        );
        let first = insert_raw(&mut conn, "e1", "t1", "future.event", json!({})).await;
        let second = insert_raw(&mut conn, "e2", "t2", "future.event", json!({})).await;
        let third = insert_raw(&mut conn, "e3", "t1", "future.event", json!({})).await;
        assert_eq!((first, second, third), (1, 2, 3));
        assert_eq!(
            store
                .latest_agent_sequence(&mut conn, Some("t1"))
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .latest_agent_sequence(&mut conn, Some("t2"))
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            store.latest_agent_sequence(&mut conn, None).await.unwrap(),
            3
        );
        assert_eq!(
            store.latest_application_sequence(&mut conn).await.unwrap(),
            3
        );
        let versions: Vec<i64> = sqlx::query_scalar(
            "SELECT stream_version FROM orchestration_events WHERE stream_id = 't1' ORDER BY sequence",
        )
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        assert_eq!(versions, vec![0, 1]);
    }

    #[tokio::test]
    async fn unknown_event_types_fail_unless_skipped() {
        let db = Database::open_memory().await.unwrap();
        let store = EventStore::new();
        let mut conn = db.writer().await;
        insert_raw(&mut conn, "e1", "t1", "future.event", json!({})).await;
        let strict = ReadAgentEvents::default();
        assert!(matches!(
            store.read_agent_events(&mut conn, &strict).await,
            Err(StoreError::Decode { .. })
        ));
        let lenient = ReadAgentEvents {
            skip_unknown_event_types: true,
            ..Default::default()
        };
        assert!(store
            .read_agent_events(&mut conn, &lenient)
            .await
            .unwrap()
            .is_empty());
        let (events, next) = store
            .read_application_events_page(&mut conn, 0, 100, true)
            .await
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(next, None);
    }

    #[tokio::test]
    async fn replay_stats_restore_prompt_references() {
        let db = Database::open_memory().await.unwrap();
        let store = EventStore::new();
        let mut conn = db.writer().await;
        let anchor = insert_raw(
            &mut conn,
            "e1",
            "t1",
            "subagent.updated",
            json!({ "id": "s1", "prompt": "a long prompt" }),
        )
        .await;
        insert_raw(
            &mut conn,
            "e2",
            "t1",
            "subagent.updated",
            json!({ "id": "s1", "prompt": "", "promptSequence": anchor }),
        )
        .await;
        let restored: String = sqlx::query_scalar(&format!(
            "SELECT {RESTORED_PAYLOAD_JSON} FROM orchestration_events WHERE event_id = 'e2'"
        ))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&restored).unwrap(),
            json!({ "id": "s1", "prompt": "a long prompt" })
        );
        let stats = store
            .agent_replay_stats(&mut conn, "t1", 0, 10, 100)
            .await
            .unwrap();
        assert_eq!(stats.event_count, 2);
        assert!(!stats.has_create_event);
        assert_eq!(
            store
                .replay_stats(&mut conn, 0, 10)
                .await
                .unwrap()
                .event_count,
            2
        );
    }

    #[test]
    fn prompt_hints_evict_the_least_recently_set() {
        let mut hints = PromptHints::default();
        for index in 0..=MAX_PROMPT_HINTS {
            hints.set(format!("k{index}"), index as i64);
        }
        assert_eq!(hints.get("k0"), None);
        assert_eq!(hints.get("k1"), Some(1));
        hints.set("k1".into(), 99);
        hints.set("fresh".into(), 7);
        assert_eq!(hints.get("k1"), Some(99));
        assert_eq!(hints.get("k2"), None);
    }

    #[test]
    fn actor_kind_follows_command_prefix_then_metadata() {
        assert_eq!(infer_actor_kind(Some("provider:x"), &json!({})), "provider");
        assert_eq!(
            infer_actor_kind(Some("server:x"), &json!({ "adapterKey": "a" })),
            "server"
        );
        assert_eq!(
            infer_actor_kind(Some("c1"), &json!({ "adapterKey": "a" })),
            "provider"
        );
        assert_eq!(infer_actor_kind(None, &json!({})), "server");
        assert_eq!(infer_actor_kind(Some("c1"), &json!({})), "client");
    }
}
