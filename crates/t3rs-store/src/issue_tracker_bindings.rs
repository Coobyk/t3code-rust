//! Which standalone issue tracker scopes each project reads beside its git host's own issues. A
//! project is bound to one tracker at most, and only while it has a row.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{Connection, SqliteConnection};
use t3rs_contracts::IssueTrackerProjectBinding;

use crate::error::{sql_error, StoreError, StoreResult};

fn wire_string<T: Serialize>(value: &T, operation: &str) -> StoreResult<String> {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => Ok(text),
        Ok(_) => Err(StoreError::decode(operation, "expected a string")),
        Err(error) => Err(StoreError::decode_json(operation, &error)),
    }
}

/// Bindings keyed by project id; pass a project id to read only that project's.
pub async fn list(
    conn: &mut SqliteConnection,
    project_id: Option<&str>,
) -> StoreResult<HashMap<String, IssueTrackerProjectBinding>> {
    const DECODE: &str = "listIssueTrackerBindings";
    let rows: Vec<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT project_id, tracker, account_id, scope, additional_scopes
         FROM issue_tracker_bindings
         WHERE ?1 IS NULL OR project_id = ?1",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error(DECODE))?;
    rows.into_iter()
        .map(
            |(project_id, tracker, account_id, scope, additional_scopes)| {
                let additional: Vec<String> = serde_json::from_str(&additional_scopes)
                    .map_err(|error| StoreError::decode_json(DECODE, &error))?;
                let mut binding = json!({ "tracker": tracker, "scope": scope });
                if let Some(account_id) = account_id {
                    binding["accountId"] = json!(account_id);
                }
                if !additional.is_empty() {
                    binding["additionalScopes"] = json!(additional);
                }
                let binding = serde_json::from_value(binding)
                    .map_err(|error| StoreError::decode_json(DECODE, &error))?;
                Ok((project_id, binding))
            },
        )
        .collect()
}

/// Saves the project's binding; `None` unbinds. `updated_at` is an ISO instant.
pub async fn set(
    conn: &mut SqliteConnection,
    project_id: &str,
    binding: Option<&IssueTrackerProjectBinding>,
    updated_at: &str,
) -> StoreResult<()> {
    const OPERATION: &str = "setIssueTrackerBinding";
    let Some(binding) = binding else {
        sqlx::query("DELETE FROM issue_tracker_bindings WHERE project_id = ?1")
            .bind(project_id)
            .execute(&mut *conn)
            .await
            .map_err(sql_error(OPERATION))?;
        return Ok(());
    };
    let account_id = binding
        .account_id
        .as_ref()
        .map(|id| wire_string(id, OPERATION))
        .transpose()?;
    let additional = serde_json::to_string(binding.additional_scopes.as_deref().unwrap_or(&[]))
        .map_err(|error| StoreError::decode_json(OPERATION, &error))?;
    sqlx::query(
        "INSERT INTO issue_tracker_bindings
           (project_id, tracker, account_id, scope, additional_scopes, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (project_id)
         DO UPDATE SET tracker = excluded.tracker, account_id = excluded.account_id,
           scope = excluded.scope, additional_scopes = excluded.additional_scopes,
           updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(wire_string(&binding.tracker, OPERATION)?)
    .bind(account_id)
    .bind(&binding.scope)
    .bind(additional)
    .bind(updated_at)
    .execute(&mut *conn)
    .await
    .map_err(sql_error(OPERATION))?;
    Ok(())
}

/// Unbinds every project that pointed at one account, when its credential is removed, and
/// forgets an added account. A `None` account is the tracker's first, which has no row.
pub async fn remove_account(
    conn: &mut SqliteConnection,
    tracker: &str,
    account_id: Option<&str>,
) -> StoreResult<()> {
    const OPERATION: &str = "removeIssueTrackerAccount";
    let mut tx = conn.begin().await.map_err(sql_error(OPERATION))?;
    sqlx::query("DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id IS ?2")
        .bind(tracker)
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .map_err(sql_error(OPERATION))?;
    if let Some(account_id) = account_id {
        sqlx::query("DELETE FROM issue_tracker_accounts WHERE tracker = ?1 AND account_id = ?2")
            .bind(tracker)
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(sql_error(OPERATION))?;
    }
    tx.commit().await.map_err(sql_error(OPERATION))
}

/// The accounts added beside each tracker's first, oldest first, as `(tracker, account_id)`.
pub async fn list_accounts(conn: &mut SqliteConnection) -> StoreResult<Vec<(String, String)>> {
    sqlx::query_as(
        "SELECT tracker, account_id FROM issue_tracker_accounts ORDER BY created_at, account_id",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(sql_error("listIssueTrackerAccounts"))
}

/// Adds an account; `created_at` is an ISO instant. Adding one twice is a constraint violation.
pub async fn add_account(
    conn: &mut SqliteConnection,
    tracker: &str,
    account_id: &str,
    created_at: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO issue_tracker_accounts (tracker, account_id, created_at) VALUES (?1, ?2, ?3)",
    )
    .bind(tracker)
    .bind(account_id)
    .bind(created_at)
    .execute(&mut *conn)
    .await
    .map_err(sql_error("addIssueTrackerAccount"))?;
    Ok(())
}
