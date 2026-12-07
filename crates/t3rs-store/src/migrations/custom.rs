//! Migrations that need more than a fixed script: conditional columns and data rewrites.

use sqlx::{Row, SqliteConnection};

use super::pull_request_key::legacy_thread_pull_request_key;
use super::Step::{self, AddColumn, Exec, ExecIgnoreError};
use super::{exec, object_exists};
use crate::message_search::{
    self, DEFERRED_COMMAND_MESSAGE_CONDITION, DELEGATED_TASK_MESSAGE_CONDITION,
};
use crate::tool_output_images::strip_unserved_tool_output_image_bytes;

pub(super) use super::settlement_repair::m066;
pub(super) use super::v2::m055;

const fn add(table: &'static str, column: &'static str, definition: &'static str) -> Step {
    AddColumn {
        table,
        column,
        definition,
    }
}

pub(super) const M006: &[Step] = &[
    Exec("ALTER TABLE projection_thread_sessions ADD COLUMN runtime_mode TEXT NOT NULL DEFAULT 'full-access'"),
    Exec("UPDATE projection_thread_sessions SET runtime_mode = 'full-access' WHERE runtime_mode IS NULL"),
];
pub(super) const M017: &[Step] = &[add("projection_threads", "archived_at", "TEXT")];
pub(super) const M021: &[Step] = &[
    add("auth_pairing_links", "label", "TEXT"),
    add("auth_sessions", "client_label", "TEXT"),
    add("auth_sessions", "client_ip_address", "TEXT"),
    add("auth_sessions", "client_user_agent", "TEXT"),
    add(
        "auth_sessions",
        "client_device_type",
        "TEXT NOT NULL DEFAULT 'unknown'",
    ),
    add("auth_sessions", "client_os", "TEXT"),
    add("auth_sessions", "client_browser", "TEXT"),
];
pub(super) const M022: &[Step] = &[add("auth_sessions", "last_connected_at", "TEXT")];
pub(super) const M023: &[Step] = &[
    ExecIgnoreError("ALTER TABLE projection_threads ADD COLUMN latest_user_message_at TEXT"),
    ExecIgnoreError("ALTER TABLE projection_threads ADD COLUMN pending_approval_count INTEGER NOT NULL DEFAULT 0"),
    ExecIgnoreError("ALTER TABLE projection_threads ADD COLUMN pending_user_input_count INTEGER NOT NULL DEFAULT 0"),
    ExecIgnoreError("ALTER TABLE projection_threads ADD COLUMN has_actionable_proposed_plan INTEGER NOT NULL DEFAULT 0"),
];
// Historical sessions cannot be mapped unambiguously to configured instances; the column stays nullable.
pub(super) const M027: &[Step] = &[
    add("provider_session_runtime", "provider_instance_id", "TEXT"),
    Exec("CREATE INDEX IF NOT EXISTS idx_provider_session_runtime_instance ON provider_session_runtime(provider_instance_id)"),
];
pub(super) const M028: &[Step] = &[
    add("projection_thread_sessions", "provider_instance_id", "TEXT"),
    Exec("CREATE INDEX IF NOT EXISTS idx_projection_thread_sessions_instance ON projection_thread_sessions(provider_instance_id)"),
];
pub(super) const M032: &[Step] = &[add("auth_pairing_links", "proof_key_thumbprint", "TEXT")];
pub(super) const M033: &[Step] = &[
    add("projection_threads", "settled_override", "TEXT"),
    add("projection_threads", "settled_at", "TEXT"),
];
pub(super) const M034: &[Step] = &[
    add("projection_threads", "snoozed_until", "TEXT"),
    add("projection_threads", "snoozed_at", "TEXT"),
];
pub(super) const M035: &[Step] = &[
    add(
        "projection_threads",
        "title_regeneration_request_id",
        "TEXT",
    ),
    add(
        "projection_threads",
        "title_regeneration_started_at",
        "TEXT",
    ),
];
pub(super) const M036: &[Step] = &[add("projection_threads", "pinned_at", "TEXT")];
pub(super) const M038: &[Step] = &[add("projection_threads", "pin_order_key", "TEXT")];
pub(super) const M039: &[Step] = &[add(
    "projection_projects",
    "default_thread_env_mode",
    "TEXT",
)];
pub(super) const M040: &[Step] = &[add("projection_projects", "favicon_path", "TEXT")];
pub(super) const M041: &[Step] = &[
    add("auth_sessions", "client_surface", "TEXT"),
    add("auth_sessions", "client_app_version", "TEXT"),
];
pub(super) const M042: &[Step] = &[add(
    "projection_threads",
    "linked_pull_request_json",
    "TEXT",
)];
pub(super) const M043: &[Step] = &[add("projection_threads", "unsettled_at", "TEXT")];
pub(super) const M045: &[Step] = &[add(
    "projection_projects",
    "auto_pull",
    "INTEGER NOT NULL DEFAULT 0",
)];
pub(super) const M047: &[Step] = &[add("projection_projects", "project_icon_json", "TEXT")];
pub(super) const M048: &[Step] = &[add(
    "projection_threads",
    "branch_pull_request_json",
    "TEXT",
)];
pub(super) const M049: &[Step] = &[add("projection_threads", "active_order_key", "TEXT")];
pub(super) const M051: &[Step] = &[add("projection_thread_messages", "context_json", "TEXT")];
pub(super) const M054: &[Step] = &[add("projection_threads", "auto_settle_disabled_at", "TEXT")];
// Whether the link's session was issued as a link, which the peer fences. Links stored before
// this column are not, and must be made again.
pub(super) const M071: &[Step] = &[add(
    "peer_environment_links",
    "fenced",
    "INTEGER NOT NULL DEFAULT 0",
)];
// Earlier builds of this change shipped the column under another migration id.
pub(super) const M087: &[Step] = &[
    add(
        "projection_projects",
        "has_custom_title",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    Exec(
        "UPDATE projection_projects
         SET has_custom_title = 1
         WHERE project_id IN (
           SELECT stream_id FROM orchestration_events
           WHERE aggregate_kind = 'project'
             AND event_type = 'project.meta-updated'
             AND json_type(payload_json, '$.title') = 'text'
         )",
    ),
];
pub(super) const M090: &[Step] = &[
    add(
        "auth_pairing_links",
        "requires_connect_approval",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    add("auth_pairing_links", "requested_client_json", "TEXT"),
    add("auth_sessions", "proof_key_thumbprint", "TEXT"),
    Exec(
        "CREATE TABLE IF NOT EXISTS auth_connect_devices (
           proof_key_thumbprint TEXT PRIMARY KEY,
           client_json TEXT,
           approved_at TEXT NOT NULL
         )",
    ),
];
pub(super) const M091: &[Step] = &[add(
    "auth_pairing_links",
    "connect_denied",
    "INTEGER NOT NULL DEFAULT 0",
)];
pub(super) const M104: &[Step] = &[add(
    "projection_projects",
    "tracked_folders_json",
    "TEXT NOT NULL DEFAULT '[]'",
)];

struct LegacyLinkedPullRequest {
    repository: String,
    number: i64,
    url: String,
}

/// A stored link is usable only with a non-blank repository and URL and a positive integer number.
fn parse_legacy_linked_pull_request(json: &str) -> Option<LegacyLinkedPullRequest> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let object = value.as_object()?;
    let repository = object.get("repository")?.as_str()?;
    let url = object.get("url")?.as_str()?;
    let number = object.get("number")?;
    let number = number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|value| value.fract() == 0.0)
            .map(|value| value as i64)
    })?;
    if repository.trim().is_empty() || url.trim().is_empty() || number < 1 {
        return None;
    }
    Some(LegacyLinkedPullRequest {
        repository: repository.to_owned(),
        number,
        url: url.to_owned(),
    })
}

pub(super) async fn m050(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        "CREATE TABLE IF NOT EXISTS projection_thread_pull_requests (
           thread_id TEXT NOT NULL,
           host TEXT NOT NULL,
           repository TEXT NOT NULL,
           number INTEGER NOT NULL,
           url TEXT NOT NULL,
           source TEXT NOT NULL,
           linked_at TEXT NOT NULL,
           snapshot_json TEXT,
           stack_json TEXT,
           PRIMARY KEY (thread_id, host, repository, number)
         )",
    )
    .await?;
    exec(
        conn,
        "CREATE INDEX IF NOT EXISTS idx_projection_thread_pull_requests_pr
         ON projection_thread_pull_requests(host, repository, number)",
    )
    .await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT thread_id, updated_at, linked_pull_request_json
         FROM projection_threads
         WHERE linked_pull_request_json IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (thread_id, updated_at, json) in rows {
        let Some(linked) = parse_legacy_linked_pull_request(&json) else {
            continue;
        };
        let key = legacy_thread_pull_request_key(&linked.repository, linked.number, &linked.url);
        sqlx::query(
            "INSERT OR IGNORE INTO projection_thread_pull_requests (
               thread_id, host, repository, number, url, source, linked_at, snapshot_json, stack_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'manual', ?6, NULL, NULL)",
        )
        .bind(thread_id)
        .bind(key.host)
        .bind(key.repository)
        .bind(linked.number)
        .bind(linked.url)
        .bind(updated_at)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

fn decode_error(message: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Decode(message.into().into())
}

/// The `pullRequests` array a legacy `linkedPullRequest` object becomes.
fn links_json(linked_pull_request_json: &str, linked_at: &str) -> Result<String, sqlx::Error> {
    let linked = parse_legacy_linked_pull_request(linked_pull_request_json)
        .ok_or_else(|| decode_error("legacy linked pull request is not decodable"))?;
    let key = legacy_thread_pull_request_key(&linked.repository, linked.number, &linked.url);
    Ok(serde_json::json!([{
        "host": key.host,
        "repository": key.repository,
        "number": key.number,
        "url": linked.url,
        "source": "manual",
        "linkedAt": linked_at,
        "snapshot": null,
        "stack": null,
    }])
    .to_string())
}

pub(super) async fn m064(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    const PAGE_SIZE: i64 = 500;
    let mut after_thread_id = String::new();
    loop {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT thread_id, json_extract(payload_json, '$.linkedPullRequest'), updated_at
             FROM orchestration_v2_projection_threads
             WHERE thread_id > ?1
               AND json_valid(payload_json)
               AND json_type(payload_json, '$.pullRequests') IS NULL
               AND json_type(payload_json, '$.linkedPullRequest') = 'object'
             ORDER BY thread_id
             LIMIT ?2",
        )
        .bind(&after_thread_id)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;
        for (thread_id, linked, updated_at) in &rows {
            let pull_requests = links_json(linked, updated_at)?;
            sqlx::query(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json = json_set(payload_json, '$.pullRequests', json(?1))
                 WHERE thread_id = ?2",
            )
            .bind(pull_requests)
            .bind(thread_id)
            .execute(&mut *conn)
            .await?;
        }
        if (rows.len() as i64) < PAGE_SIZE {
            break;
        }
        after_thread_id = rows.last().map(|row| row.0.clone()).unwrap_or_default();
    }

    // Normalize the source events too, so rebuilding projections cannot restore the old shape.
    let mut after_sequence = 0_i64;
    loop {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT sequence, json_extract(payload_json, '$.linkedPullRequest'),
               json_extract(payload_json, '$.updatedAt')
             FROM orchestration_events
             WHERE sequence > ?1
               AND application_event_version = 2 AND aggregate_kind = 'thread'
               AND event_type LIKE 'thread.%'
               AND json_valid(payload_json)
               AND json_type(payload_json, '$.pullRequests') IS NULL
               AND json_type(payload_json, '$.linkedPullRequest') = 'object'
             ORDER BY sequence
             LIMIT ?2",
        )
        .bind(after_sequence)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;
        for (sequence, linked, updated_at) in &rows {
            let pull_requests = links_json(linked, updated_at)?;
            sqlx::query(
                "UPDATE orchestration_events
                 SET payload_json = json_set(payload_json, '$.pullRequests', json(?1))
                 WHERE sequence = ?2",
            )
            .bind(pull_requests)
            .bind(sequence)
            .execute(&mut *conn)
            .await?;
        }
        if (rows.len() as i64) < PAGE_SIZE {
            break;
        }
        after_sequence = rows.last().map(|row| row.0).unwrap_or(after_sequence);
    }
    Ok(())
}

/// Trigrams match 3+ character substrings without a scan, ignoring case and accents.
/// Only finished messages are indexed, apostrophes folded as queries fold them.
pub(super) async fn m069(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    // Older SQLite builds may lack these FTS5 options; search can scan messages instead. Only
    // SQLITE_ERROR signals unsupported options: disk and I/O failures must fail the migration so
    // the next startup retries creating the index.
    let created = exec(
        conn,
        "CREATE VIRTUAL TABLE orchestration_v2_message_search USING fts5(
           text,
           content = '',
           contentless_delete = 1,
           tokenize = 'trigram remove_diacritics 1'
         )",
    )
    .await;
    if let Err(error) = created {
        if crate::error::sqlite_primary_code(&error) == Some(1) {
            tracing::warn!(%error, "Message search index unavailable; search will scan messages.");
            return Ok(());
        }
        return Err(error);
    }
    message_search::create_triggers(conn).await?;
    exec(
        conn,
        &format!(
            "INSERT INTO orchestration_v2_message_search (rowid, text)
             SELECT messages.rowid, {text}
             FROM orchestration_v2_projection_messages AS messages
             WHERE {condition}
               AND json_extract(messages.payload_json, '$.text') IS NOT NULL",
            text = message_search::indexed_message_text("messages.payload_json"),
            condition = message_search::indexed_message_condition("messages"),
        ),
    )
    .await
}

pub(super) async fn m074(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    if !object_exists(conn, "orchestration_v2_message_search").await? {
        return Ok(());
    }
    // Legacy placeholders stay indexed until rebuild; FTS deletes can overflow last_insert_rowid at commit.
    exec(conn, "DROP TRIGGER orchestration_v2_message_search_insert").await?;
    exec(conn, "DROP TRIGGER orchestration_v2_message_search_update").await?;
    exec(conn, "DROP TRIGGER orchestration_v2_message_search_delete").await?;
    message_search::create_triggers(conn).await
}

pub(super) async fn m081(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        "ALTER TABLE orchestration_v2_projection_messages ADD COLUMN search_text TEXT",
    )
    .await?;
    // Migration 74's triggers index the stored text, where a quote's words are percent-encoded.
    // Recreated now that search_text exists, they index it, and the backfill below re-indexes
    // every message that reads differently.
    message_search::recreate_triggers(conn).await?;
    // Only messages holding a citation link read differently. The raw check first skips parsing
    // the JSON of every other message.
    const PAGE_SIZE: i64 = 500;
    let mut after_message_id = String::new();
    loop {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT message_id, json_extract(payload_json, '$.text')
             FROM orchestration_v2_projection_messages
             WHERE message_id > ?1
               AND payload_json LIKE '%t3-citation://%'
               AND json_type(payload_json, '$.text') = 'text'
             ORDER BY message_id
             LIMIT ?2",
        )
        .bind(&after_message_id)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;
        for (message_id, text) in &rows {
            let Some(search_text) = message_search::readable_search_text(text) else {
                continue;
            };
            sqlx::query(
                "UPDATE orchestration_v2_projection_messages SET search_text = ?1 WHERE message_id = ?2",
            )
            .bind(search_text)
            .bind(message_id)
            .execute(&mut *conn)
            .await?;
        }
        if (rows.len() as i64) < PAGE_SIZE {
            break;
        }
        after_message_id = rows.last().map(|row| row.0.clone()).unwrap_or_default();
    }
    Ok(())
}

/// A turn start finds these few rows of a long thread without reading the rest of its history.
/// The turn-start reads must spell the same predicates.
pub(super) async fn m100(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        &format!(
            "CREATE INDEX IF NOT EXISTS orchestration_v2_projection_messages_deferred_command_idx
             ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
             WHERE {}",
            &*DEFERRED_COMMAND_MESSAGE_CONDITION
        ),
    )
    .await?;
    exec(
        conn,
        "CREATE INDEX IF NOT EXISTS orchestration_v2_projection_subagents_routable_idx
         ON orchestration_v2_projection_subagents(thread_id, subagent_id)
         WHERE origin = 'provider_native' AND status = 'completed'",
    )
    .await?;
    exec(
        conn,
        "CREATE INDEX IF NOT EXISTS orchestration_v2_projection_context_transfers_fork_idx
         ON orchestration_v2_projection_context_transfers(target_thread_id)
         WHERE type = 'fork'",
    )
    .await
}

/// Finalizing a delegated task finds its tasks' runs and the child's wakes without reading the
/// child's history.
pub(super) async fn m101(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        "CREATE INDEX IF NOT EXISTS orchestration_v2_projection_runs_delegated_task_idx
         ON orchestration_v2_projection_runs(thread_id, json_extract(payload_json, '$.delegatedTaskId'))
         WHERE json_valid(payload_json) AND json_extract(payload_json, '$.delegatedTaskId') IS NOT NULL",
    )
    .await?;
    exec(
        conn,
        &format!(
            "CREATE INDEX IF NOT EXISTS orchestration_v2_projection_messages_delegated_task_idx
             ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
             WHERE {DELEGATED_TASK_MESSAGE_CONDITION}"
        ),
    )
    .await
}

/// The turn-start read now matches every slash command; a partial index is only used when its
/// predicate spells the read's condition, so rebuild the one migration 100 made.
pub(super) async fn m107(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        "DROP INDEX IF EXISTS orchestration_v2_projection_messages_deferred_command_idx",
    )
    .await?;
    exec(
        conn,
        &format!(
            "CREATE INDEX orchestration_v2_projection_messages_deferred_command_idx
             ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
             WHERE {}",
            &*DEFERRED_COMMAND_MESSAGE_CONDITION
        ),
    )
    .await
}

pub(super) async fn m130(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    message_search::recreate_triggers(conn).await?;
    message_search::rebuild_in_transaction(conn).await
}

fn stripped_payload_json(payload_json: &str) -> Result<Option<String>, sqlx::Error> {
    let item: serde_json::Value =
        serde_json::from_str(payload_json).map_err(|error| decode_error(error.to_string()))?;
    Ok(strip_unserved_tool_output_image_bytes(&item).map(|stripped| stripped.to_string()))
}

/// Ingest strips these bytes now; slim rows stored earlier, events too so a projection rebuild
/// cannot restore them. Pages hold keys only: old payloads can carry many MB of image data each,
/// so they load one at a time.
pub(super) async fn m133(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    const PAGE_SIZE: i64 = 200;
    // Page by rowid: walking the TEXT primary key's index costs a random table read per row.
    let mut after_rowid = 0_i64;
    loop {
        let rowids: Vec<i64> = sqlx::query_scalar(
            "SELECT rowid
             FROM orchestration_v2_projection_turn_items
             WHERE rowid > ?1
               AND type = 'dynamic_tool'
               AND instr(payload_json, 'image') > 0
               AND json_valid(payload_json)
             ORDER BY rowid
             LIMIT ?2",
        )
        .bind(after_rowid)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;
        for rowid in &rowids {
            let row = sqlx::query(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE rowid = ?1",
            )
            .bind(rowid)
            .fetch_one(&mut *conn)
            .await?;
            let payload: String = row.try_get(0)?;
            let Some(stripped) = stripped_payload_json(&payload)? else {
                continue;
            };
            sqlx::query(
                "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?1 WHERE rowid = ?2",
            )
            .bind(stripped)
            .bind(rowid)
            .execute(&mut *conn)
            .await?;
        }
        if (rowids.len() as i64) < PAGE_SIZE {
            break;
        }
        after_rowid = rowids.last().copied().unwrap_or(after_rowid);
    }

    let mut after_sequence = 0_i64;
    loop {
        let sequences: Vec<i64> = sqlx::query_scalar(
            "SELECT sequence
             FROM orchestration_events
             WHERE sequence > ?1
               AND application_event_version = 2 AND aggregate_kind = 'thread'
               AND event_type = 'turn-item.updated'
               AND instr(payload_json, 'image') > 0
               AND json_valid(payload_json)
               AND json_extract(payload_json, '$.type') = 'dynamic_tool'
             ORDER BY sequence
             LIMIT ?2",
        )
        .bind(after_sequence)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;
        for sequence in &sequences {
            let payload: String = sqlx::query_scalar(
                "SELECT payload_json FROM orchestration_events WHERE sequence = ?1",
            )
            .bind(sequence)
            .fetch_one(&mut *conn)
            .await?;
            let Some(stripped) = stripped_payload_json(&payload)? else {
                continue;
            };
            sqlx::query("UPDATE orchestration_events SET payload_json = ?1 WHERE sequence = ?2")
                .bind(stripped)
                .bind(sequence)
                .execute(&mut *conn)
                .await?;
        }
        if (sequences.len() as i64) < PAGE_SIZE {
            break;
        }
        after_sequence = sequences.last().copied().unwrap_or(after_sequence);
    }
    Ok(())
}

/// Runs the data migration registered under `id`.
pub(super) async fn run(id: i64, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    match id {
        50 => m050(conn).await,
        55 => m055(conn).await,
        64 => m064(conn).await,
        66 => m066(conn).await,
        69 => m069(conn).await,
        74 => m074(conn).await,
        81 => m081(conn).await,
        100 => m100(conn).await,
        101 => m101(conn).await,
        107 => m107(conn).await,
        130 => m130(conn).await,
        133 => m133(conn).await,
        other => Err(sqlx::Error::Protocol(format!(
            "migration {other} has no data step"
        ))),
    }
}
