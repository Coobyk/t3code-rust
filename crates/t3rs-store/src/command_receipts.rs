//! Command receipts: the durable record that a command id was accepted or rejected.
//!
//! Receipts outlive pruned events; dropping one would let an old command id run a second time.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::error::{sql_error, StoreError, StoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptAggregateKind {
    Project,
    Thread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptStatus {
    Accepted,
    Rejected,
}

impl ReceiptAggregateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Thread => "thread",
        }
    }
}

impl ReceiptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandReceipt {
    pub command_id: String,
    pub aggregate_kind: ReceiptAggregateKind,
    /// The project or thread id, per `aggregate_kind`.
    pub aggregate_id: String,
    pub command_type: String,
    /// ISO-8601 UTC timestamp.
    pub accepted_at: String,
    pub result_sequence: u64,
    pub status: ReceiptStatus,
    pub error: Option<String>,
}

impl CommandReceipt {
    /// The thread id, or `None` for a project command's receipt.
    pub fn thread_id(&self) -> Option<&str> {
        (self.aggregate_kind == ReceiptAggregateKind::Thread).then_some(self.aggregate_id.as_str())
    }

    /// The project id, or `None` for a thread command's receipt.
    pub fn project_id(&self) -> Option<&str> {
        (self.aggregate_kind == ReceiptAggregateKind::Project).then_some(self.aggregate_id.as_str())
    }
}

const INSERT_SQL: &str = "
    INSERT INTO orchestration_command_receipts (
      command_id, aggregate_kind, aggregate_id, command_type, accepted_at, result_sequence,
      status, error
    )
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

fn bind_receipt<'q>(
    sql: &'q str,
    receipt: &'q CommandReceipt,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    sqlx::query(sql)
        .bind(&receipt.command_id)
        .bind(receipt.aggregate_kind.as_str())
        .bind(&receipt.aggregate_id)
        .bind(&receipt.command_type)
        .bind(&receipt.accepted_at)
        .bind(receipt.result_sequence as i64)
        .bind(receipt.status.as_str())
        .bind(&receipt.error)
}

/// Reserves the receipt. Returns `false` when the command id already has one, which is left
/// untouched.
pub async fn insert_if_absent(
    conn: &mut SqliteConnection,
    receipt: &CommandReceipt,
) -> StoreResult<bool> {
    let sql = format!("{INSERT_SQL} ON CONFLICT(command_id) DO NOTHING RETURNING command_id");
    let rows = bind_receipt(&sql, receipt)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_error(
            "OrchestrationCommandReceiptRepository.insertIfAbsent:query",
        ))?;
    Ok(rows.len() == 1)
}

pub async fn upsert(conn: &mut SqliteConnection, receipt: &CommandReceipt) -> StoreResult<()> {
    let sql = format!(
        "{INSERT_SQL}
         ON CONFLICT (command_id)
         DO UPDATE SET
           aggregate_kind = excluded.aggregate_kind,
           aggregate_id = excluded.aggregate_id,
           command_type = excluded.command_type,
           accepted_at = excluded.accepted_at,
           result_sequence = excluded.result_sequence,
           status = excluded.status,
           error = excluded.error"
    );
    bind_receipt(&sql, receipt)
        .execute(&mut *conn)
        .await
        .map_err(sql_error(
            "OrchestrationCommandReceiptRepository.upsert:query",
        ))?;
    Ok(())
}

pub async fn get_by_command_id(
    conn: &mut SqliteConnection,
    command_id: &str,
) -> StoreResult<Option<CommandReceipt>> {
    const DECODE: &str = "OrchestrationCommandReceiptRepository.getByCommandId:decode";
    type Row = (
        String,
        String,
        String,
        String,
        String,
        i64,
        String,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT command_id, aggregate_kind, aggregate_id, command_type, accepted_at,
           result_sequence, status, error
         FROM orchestration_command_receipts
         WHERE command_id = ?1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(sql_error(
        "OrchestrationCommandReceiptRepository.getByCommandId:query",
    ))?;
    let Some((command_id, kind, aggregate_id, command_type, accepted_at, sequence, status, error)) =
        row
    else {
        return Ok(None);
    };
    Ok(Some(CommandReceipt {
        command_id,
        aggregate_kind: match kind.as_str() {
            "project" => ReceiptAggregateKind::Project,
            "thread" => ReceiptAggregateKind::Thread,
            _ => return Err(StoreError::decode(DECODE, "unknown aggregateKind")),
        },
        aggregate_id,
        command_type,
        accepted_at,
        result_sequence: u64::try_from(sequence)
            .map_err(|_| StoreError::decode(DECODE, "negative resultSequence"))?,
        status: match status.as_str() {
            "accepted" => ReceiptStatus::Accepted,
            "rejected" => ReceiptStatus::Rejected,
            _ => return Err(StoreError::decode(DECODE, "unknown status")),
        },
        error,
    }))
}

/// The receipt when it belongs to a thread command; `None` for project command ids.
pub async fn get_thread_receipt(
    conn: &mut SqliteConnection,
    command_id: &str,
) -> StoreResult<Option<CommandReceipt>> {
    Ok(get_by_command_id(conn, command_id)
        .await?
        .filter(|receipt| receipt.aggregate_kind == ReceiptAggregateKind::Thread))
}

/// The receipt when it belongs to a project command; `None` for thread command ids.
pub async fn get_project_receipt(
    conn: &mut SqliteConnection,
    command_id: &str,
) -> StoreResult<Option<CommandReceipt>> {
    Ok(get_by_command_id(conn, command_id)
        .await?
        .filter(|receipt| receipt.aggregate_kind == ReceiptAggregateKind::Project))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::Database;

    fn receipt(status: ReceiptStatus, sequence: u64) -> CommandReceipt {
        CommandReceipt {
            command_id: "cmd-1".into(),
            aggregate_kind: ReceiptAggregateKind::Thread,
            aggregate_id: "thread-1".into(),
            command_type: "thread.create".into(),
            accepted_at: "2026-01-01T00:00:00.000Z".into(),
            result_sequence: sequence,
            status,
            error: None,
        }
    }

    #[tokio::test]
    async fn insert_if_absent_keeps_the_first_receipt() {
        let db = Database::open_memory().await.unwrap();
        let mut conn = db.writer().await;
        let first = receipt(ReceiptStatus::Accepted, 3);
        assert!(insert_if_absent(&mut conn, &first).await.unwrap());
        let mut second = receipt(ReceiptStatus::Rejected, 9);
        second.error = Some("nope".into());
        assert!(!insert_if_absent(&mut conn, &second).await.unwrap());
        assert_eq!(
            get_by_command_id(&mut conn, "cmd-1").await.unwrap(),
            Some(first)
        );
    }

    #[tokio::test]
    async fn upsert_replaces_and_kind_filters_apply() {
        let db = Database::open_memory().await.unwrap();
        let mut conn = db.writer().await;
        upsert(&mut conn, &receipt(ReceiptStatus::Accepted, 0))
            .await
            .unwrap();
        let mut rejected = receipt(ReceiptStatus::Rejected, 4);
        rejected.error = Some("invalid".into());
        upsert(&mut conn, &rejected).await.unwrap();
        assert_eq!(
            get_thread_receipt(&mut conn, "cmd-1").await.unwrap(),
            Some(rejected)
        );
        assert_eq!(get_project_receipt(&mut conn, "cmd-1").await.unwrap(), None);
        assert_eq!(get_by_command_id(&mut conn, "missing").await.unwrap(), None);
    }
}
