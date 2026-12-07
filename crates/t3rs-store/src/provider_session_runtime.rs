//! The last known provider runtime per thread: what to resume after a restart.

use serde_json::Value;
use sqlx::SqliteConnection;
use t3rs_contracts::{AgentSessionImportSource, RuntimeMode};

use crate::error::{ErrorCorrelation, StoreError, StoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSessionRuntimeStatus {
    Starting,
    Running,
    Stopped,
    Error,
}

impl ProviderSessionRuntimeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Starting, Self::Running, Self::Stopped, Self::Error]
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSessionRuntime {
    pub thread_id: String,
    pub provider_name: String,
    pub provider_instance_id: Option<String>,
    pub adapter_key: String,
    pub runtime_mode: RuntimeMode,
    pub status: ProviderSessionRuntimeStatus,
    /// ISO-8601 UTC timestamp.
    pub last_seen_at: String,
    pub resume_cursor: Option<Value>,
    pub runtime_payload: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnConflict {
    #[default]
    Update,
    Ignore,
}

#[derive(sqlx::FromRow)]
struct Row {
    thread_id: String,
    provider_name: String,
    provider_instance_id: Option<String>,
    adapter_key: String,
    runtime_mode: String,
    status: String,
    last_seen_at: String,
    resume_cursor_json: Option<String>,
    runtime_payload_json: Option<String>,
}

const COLUMNS: &str = "thread_id, provider_name, provider_instance_id, adapter_key, runtime_mode,
    status, last_seen_at, resume_cursor_json, runtime_payload_json";

const INSERT_SQL: &str = "
    INSERT INTO provider_session_runtime (
      thread_id, provider_name, provider_instance_id, adapter_key, runtime_mode, status,
      last_seen_at, resume_cursor_json, runtime_payload_json
    )
    VALUES (
      ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
      CASE WHEN json_type(?9) = 'object' THEN json_remove(?9, '$.importedTranscripts') ELSE ?9 END
    )";

// Runtime payloads may be stale; only `record_imported_transcript` can change source records.
const UPDATE_ON_CONFLICT_SQL: &str = "
    ON CONFLICT (thread_id)
    DO UPDATE SET
      provider_name = excluded.provider_name,
      provider_instance_id = excluded.provider_instance_id,
      adapter_key = excluded.adapter_key,
      runtime_mode = excluded.runtime_mode,
      status = excluded.status,
      last_seen_at = excluded.last_seen_at,
      resume_cursor_json = excluded.resume_cursor_json,
      runtime_payload_json = CASE
        WHEN json_type(
          CASE
            WHEN json_valid(provider_session_runtime.runtime_payload_json)
            THEN provider_session_runtime.runtime_payload_json
            ELSE '{}'
          END,
          '$.importedTranscripts'
        ) IS NOT NULL
        THEN json_set(
          CASE
            WHEN json_type(excluded.runtime_payload_json) = 'object'
            THEN excluded.runtime_payload_json
            ELSE '{}'
          END,
          '$.importedTranscripts',
          json_extract(provider_session_runtime.runtime_payload_json, '$.importedTranscripts')
        )
        ELSE excluded.runtime_payload_json
      END";

fn sql_error(
    operation: &'static str,
    thread_id: Option<&str>,
) -> impl FnOnce(sqlx::Error) -> StoreError {
    let correlation = thread_id.map(|id| ErrorCorrelation::ThreadId(id.to_owned()));
    move |source| {
        let error = StoreError::sql(operation, source);
        match correlation {
            Some(correlation) => error.with_correlation(correlation),
            None => error,
        }
    }
}

fn decode_row(row: Row, operation: &str) -> StoreResult<ProviderSessionRuntime> {
    let thread_id = row.thread_id.clone();
    let decode = move || -> StoreResult<ProviderSessionRuntime> {
        let json = |text: Option<String>| -> StoreResult<Option<Value>> {
            text.as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| StoreError::decode_json(operation, &error))
        };
        let runtime_mode = RuntimeMode::from(row.runtime_mode);
        if !runtime_mode.is_known() {
            return Err(StoreError::decode(operation, "unknown runtimeMode"));
        }
        Ok(ProviderSessionRuntime {
            runtime_mode,
            status: ProviderSessionRuntimeStatus::parse(&row.status)
                .ok_or_else(|| StoreError::decode(operation, "unknown status"))?,
            resume_cursor: json(row.resume_cursor_json)?,
            runtime_payload: json(row.runtime_payload_json)?,
            thread_id: row.thread_id,
            provider_name: row.provider_name,
            provider_instance_id: row.provider_instance_id,
            adapter_key: row.adapter_key,
            last_seen_at: row.last_seen_at,
        })
    };
    decode().map_err(|error| error.with_correlation(ErrorCorrelation::ThreadId(thread_id)))
}

/// Writes the thread's runtime. Imported-transcript records already stored for the thread
/// survive the write, and any in `runtime.runtime_payload` are ignored.
pub async fn upsert(
    conn: &mut SqliteConnection,
    runtime: &ProviderSessionRuntime,
    on_conflict: OnConflict,
) -> StoreResult<()> {
    let conflict = match on_conflict {
        OnConflict::Update => UPDATE_ON_CONFLICT_SQL,
        OnConflict::Ignore => "ON CONFLICT (thread_id) DO NOTHING",
    };
    let sql = format!("{INSERT_SQL} {conflict}");
    sqlx::query(&sql)
        .bind(&runtime.thread_id)
        .bind(&runtime.provider_name)
        .bind(&runtime.provider_instance_id)
        .bind(&runtime.adapter_key)
        .bind(runtime.runtime_mode.as_str())
        .bind(runtime.status.as_str())
        .bind(&runtime.last_seen_at)
        .bind(runtime.resume_cursor.as_ref().map(Value::to_string))
        .bind(runtime.runtime_payload.as_ref().map(Value::to_string))
        .execute(&mut *conn)
        .await
        .map_err(sql_error(
            "ProviderSessionRuntimeRepository.upsert:query",
            Some(&runtime.thread_id),
        ))?;
    Ok(())
}

/// Records an imported transcript on the thread's runtime, replacing an earlier record of the
/// same provider instance and file. A thread without a runtime row is left alone.
pub async fn record_imported_transcript(
    conn: &mut SqliteConnection,
    thread_id: &str,
    source: &AgentSessionImportSource,
) -> StoreResult<()> {
    let source = serde_json::to_string(source).map_err(|error| {
        StoreError::decode_json(
            "ProviderSessionRuntimeRepository.recordImportedTranscript:encodeRequest",
            &error,
        )
        .with_correlation(ErrorCorrelation::ThreadId(thread_id.to_owned()))
    })?;
    sqlx::query(
        "WITH current_runtime AS (
           SELECT CASE
             WHEN json_valid(runtime_payload_json) THEN CASE
               WHEN json_type(runtime_payload_json) = 'object' THEN runtime_payload_json
               ELSE '{}'
             END
             ELSE '{}'
           END AS payload
           FROM provider_session_runtime
           WHERE thread_id = ?1
         )
         UPDATE provider_session_runtime
         SET runtime_payload_json = (
           SELECT json_set(
             payload,
             '$.importedTranscripts',
             json((
               SELECT json_group_array(json(value))
               FROM (
                 SELECT value
                 FROM json_each(CASE
                   WHEN json_type(payload, '$.importedTranscripts') = 'array'
                   THEN json_extract(payload, '$.importedTranscripts')
                   ELSE '[]'
                 END)
                 WHERE CASE
                   WHEN type = 'object' THEN
                     json_extract(value, '$.providerInstanceId')
                       IS NOT json_extract(?2, '$.providerInstanceId')
                     OR json_extract(value, '$.filePath') IS NOT json_extract(?2, '$.filePath')
                   ELSE 0
                 END
                 UNION ALL
                 SELECT ?2 AS value
               )
             ))
           )
           FROM current_runtime
         )
         WHERE thread_id = ?1",
    )
    .bind(thread_id)
    .bind(source)
    .execute(&mut *conn)
    .await
    .map_err(sql_error(
        "ProviderSessionRuntimeRepository.recordImportedTranscript:query",
        Some(thread_id),
    ))?;
    Ok(())
}

pub async fn get_by_thread_id(
    conn: &mut SqliteConnection,
    thread_id: &str,
) -> StoreResult<Option<ProviderSessionRuntime>> {
    let sql = format!("SELECT {COLUMNS} FROM provider_session_runtime WHERE thread_id = ?1");
    let row: Option<Row> = sqlx::query_as(&sql)
        .bind(thread_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql_error(
            "ProviderSessionRuntimeRepository.getByThreadId:query",
            Some(thread_id),
        ))?;
    row.map(|row| {
        decode_row(
            row,
            "ProviderSessionRuntimeRepository.getByThreadId:decodeRow",
        )
    })
    .transpose()
}

/// Runtimes, least recently seen first. A row that does not decode is logged and skipped, so
/// one bad row cannot hide every other thread's runtime.
pub async fn list(
    conn: &mut SqliteConnection,
    exclude_stopped: bool,
) -> StoreResult<Vec<ProviderSessionRuntime>> {
    let filter = if exclude_stopped {
        "WHERE status != 'stopped'"
    } else {
        ""
    };
    let sql = format!(
        "SELECT {COLUMNS} FROM provider_session_runtime {filter}
         ORDER BY last_seen_at ASC, thread_id ASC"
    );
    let rows: Vec<Row> = sqlx::query_as(&sql)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_error(
            "ProviderSessionRuntimeRepository.list:query",
            None,
        ))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let thread_id = row.thread_id.clone();
            decode_row(row, "ProviderSessionRuntimeRepository.list:decodeRows")
                .inspect_err(|error| {
                    tracing::warn!(%thread_id, %error, "provider.session.runtime.row-skipped");
                })
                .ok()
        })
        .collect())
}

pub async fn delete_by_thread_id(conn: &mut SqliteConnection, thread_id: &str) -> StoreResult<()> {
    sqlx::query("DELETE FROM provider_session_runtime WHERE thread_id = ?1")
        .bind(thread_id)
        .execute(&mut *conn)
        .await
        .map_err(sql_error(
            "ProviderSessionRuntimeRepository.deleteByThreadId:query",
            Some(thread_id),
        ))?;
    Ok(())
}
