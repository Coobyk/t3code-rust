//! Migration 055: the orchestration V2 schema and the move of its events into the shared log.

use serde_json::{json, Map, Value};
use sqlx::SqliteConnection;

use super::{exec, run_script};

pub(super) async fn m055(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    run_script(conn, include_str!("sql/v2/Base.sql")).await?;
    run_script(conn, include_str!("sql/v2/Subagents.sql")).await?;
    run_script(conn, include_str!("sql/v2/Foundation.sql")).await?;
    run_script(conn, include_str!("sql/v2/ProviderSessionBindings.sql")).await?;
    run_script(conn, include_str!("sql/v2/ThreadLaunchWorkflows.sql")).await?;
    application_event_source(conn).await?;
    run_script(conn, include_str!("sql/v2/EffectCancellation.sql")).await?;
    run_script(conn, include_str!("sql/v2/ScheduledTasks.sql")).await?;
    run_script(conn, include_str!("sql/v2/LegacyV1ImportState.sql")).await?;
    run_script(
        conn,
        include_str!("sql/v2/ApplicationEventSequenceIndexes.sql"),
    )
    .await?;
    run_script(conn, include_str!("sql/v2/RecoveryIndexes.sql")).await?;
    run_script(conn, include_str!("sql/v2/ShellIndexes.sql")).await
}

fn decode_json(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|error| sqlx::Error::Decode(error.to_string().into()))
}

const INSERT_EVENT_COLUMNS: &str = "
    event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, command_id,
    causation_event_id, correlation_id, actor_kind, payload_json, metadata_json,
    application_event_version";

#[derive(sqlx::FromRow)]
struct LegacyV2Event {
    event_id: String,
    command_id: Option<String>,
    thread_id: String,
    run_id: Option<String>,
    node_id: Option<String>,
    driver: Option<String>,
    provider_instance_id: Option<String>,
    raw_event_id: Option<String>,
    event_type: String,
    occurred_at: String,
    payload_json: String,
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    project_id: String,
    title: String,
    workspace_root: String,
    default_model_selection_json: Option<String>,
    scripts_json: String,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

/// Makes `orchestration_events` the single application event source: V2 rows move into it,
/// current projects are re-baselined, and V2 receipts join the shared receipt table.
async fn application_event_source(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    exec(
        conn,
        "ALTER TABLE orchestration_events ADD COLUMN application_event_version INTEGER NOT NULL DEFAULT 1",
    )
    .await?;
    exec(
        conn,
        "CREATE INDEX idx_orchestration_events_application_sequence
         ON orchestration_events(application_event_version, sequence)",
    )
    .await?;
    exec(
        conn,
        "ALTER TABLE orchestration_command_receipts ADD COLUMN command_type TEXT NOT NULL DEFAULT 'legacy'",
    )
    .await?;

    let events: Vec<LegacyV2Event> = sqlx::query_as(
        "SELECT event_id, command_id, thread_id, run_id, node_id, driver, provider_instance_id,
           raw_event_id, event_type, occurred_at, payload_json
         FROM orchestration_v2_events
         ORDER BY sequence ASC",
    )
    .fetch_all(&mut *conn)
    .await?;
    for event in events {
        let mut metadata = Map::new();
        metadata.insert("applicationEventVersion".into(), json!(2));
        for (key, value) in [
            ("runId", &event.run_id),
            ("nodeId", &event.node_id),
            ("driver", &event.driver),
            ("providerInstanceId", &event.provider_instance_id),
            ("rawEventId", &event.raw_event_id),
        ] {
            if let Some(value) = value {
                metadata.insert(key.into(), json!(value));
            }
        }
        sqlx::query(&format!(
            "INSERT INTO orchestration_events ({INSERT_EVENT_COLUMNS})
             SELECT ?1, 'thread', ?2,
               COALESCE(
                 (SELECT MAX(stream_version) + 1 FROM orchestration_events
                  WHERE aggregate_kind = 'thread' AND stream_id = ?2),
                 0
               ),
               ?3, ?4, ?5, NULL, ?5, ?6, ?7, ?8, 2
             WHERE NOT EXISTS (SELECT 1 FROM orchestration_events WHERE event_id = ?1)"
        ))
        .bind(&event.event_id)
        .bind(&event.thread_id)
        .bind(&event.event_type)
        .bind(&event.occurred_at)
        .bind(&event.command_id)
        .bind(if event.raw_event_id.is_none() {
            "server"
        } else {
            "provider"
        })
        .bind(&event.payload_json)
        .bind(Value::Object(metadata).to_string())
        .execute(&mut *conn)
        .await?;
    }

    // Re-baseline current rows so shared-log rebuilds preserve pre-migration project state.
    let projects: Vec<ProjectRow> = sqlx::query_as(
        "SELECT project_id, title, workspace_root, default_model_selection_json, scripts_json,
           created_at, updated_at, deleted_at
         FROM projection_projects
         ORDER BY created_at ASC, project_id ASC",
    )
    .fetch_all(&mut *conn)
    .await?;
    // The marker predates the final migration numbering and is part of stored event ids.
    let migration_metadata = json!({ "applicationEventVersion": 2, "migration": 39 }).to_string();
    for project in projects {
        let created_event_id = format!("migration:39:project:{}:baseline", project.project_id);
        let created_payload = json!({
            "projectId": project.project_id,
            "title": project.title,
            "workspaceRoot": project.workspace_root,
            "defaultModelSelection": match &project.default_model_selection_json {
                Some(text) => decode_json(text)?,
                None => Value::Null,
            },
            "scripts": decode_json(&project.scripts_json)?,
            "createdAt": project.created_at,
            "updatedAt": project.updated_at,
        });
        sqlx::query(&format!(
            "INSERT INTO orchestration_events ({INSERT_EVENT_COLUMNS})
             VALUES (?1, 'project', ?2,
               COALESCE(
                 (SELECT MAX(stream_version) + 1 FROM orchestration_events
                  WHERE aggregate_kind = 'project' AND stream_id = ?2),
                 0
               ),
               'project.created', ?3, NULL, NULL, NULL, 'server', ?4, ?5, 2)"
        ))
        .bind(&created_event_id)
        .bind(&project.project_id)
        .bind(&project.updated_at)
        .bind(created_payload.to_string())
        .bind(&migration_metadata)
        .execute(&mut *conn)
        .await?;

        if let Some(deleted_at) = &project.deleted_at {
            let deleted_payload =
                json!({ "projectId": project.project_id, "deletedAt": deleted_at }).to_string();
            sqlx::query(&format!(
                "INSERT INTO orchestration_events ({INSERT_EVENT_COLUMNS})
                 VALUES (?1, 'project', ?2,
                   (SELECT MAX(stream_version) + 1 FROM orchestration_events
                    WHERE aggregate_kind = 'project' AND stream_id = ?2),
                   'project.deleted', ?3, NULL, ?4, NULL, 'server', ?5, ?6, 2)"
            ))
            .bind(format!(
                "migration:39:project:{}:deleted",
                project.project_id
            ))
            .bind(&project.project_id)
            .bind(deleted_at)
            .bind(&created_event_id)
            .bind(deleted_payload)
            .bind(&migration_metadata)
            .execute(&mut *conn)
            .await?;
        }
    }

    exec(
        conn,
        "INSERT INTO orchestration_command_receipts (
           command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error,
           command_type
         )
         SELECT
           command_id, 'thread', thread_id, accepted_at,
           COALESCE(
             (SELECT MAX(events.sequence) FROM orchestration_events events
              WHERE events.application_event_version = 2
                AND events.command_id = receipts.command_id),
             0
           ),
           status, error, command_type
         FROM orchestration_v2_command_receipts receipts
         WHERE TRUE
         ON CONFLICT(command_id) DO NOTHING",
    )
    .await
}
