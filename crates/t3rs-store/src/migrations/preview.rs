//! Reconciles V2 preview builds, which shipped `OrchestrationV2` under ids 53/54.
//!
//! Their schema and import progress are preserved while the ids main later assigned are reserved.

use sqlx::{Connection, SqliteConnection};

use super::{column_exists, exec};
use crate::error::{sql_error, MigrationErrorKind, StoreError, StoreResult};

const OPERATION: &str = "Migrations.reconcileV2PreviewMigration";

enum PreviewId {
    None,
    Invalid,
    At(i64),
}

fn v2_preview_id(history: &[(i64, String)]) -> PreviewId {
    let later: Vec<&(i64, String)> = history.iter().filter(|(id, _)| *id >= 53).collect();
    let Some(legacy) = later
        .iter()
        .find(|(id, name)| name == "OrchestrationV2" && (*id == 53 || *id == 54))
    else {
        return PreviewId::None;
    };
    let valid = later.iter().all(|row| {
        std::ptr::eq(*row, *legacy)
            || (legacy.0 == 54
                && ((row.0 == 53 && row.1 == "PullRequestFilesViewed")
                    || (row.0 == 55 && row.1 == "RemoveRedundantProjectionIndexes")))
    });
    if valid {
        PreviewId::At(legacy.0)
    } else {
        PreviewId::Invalid
    }
}

/// The history as startup's preview reconciliation leaves it, or `None` when startup rejects it.
pub fn reconciled_v2_preview_history(history: &[(i64, String)]) -> Option<Vec<(i64, String)>> {
    match v2_preview_id(history) {
        PreviewId::None => Some(history.to_vec()),
        PreviewId::Invalid => None,
        PreviewId::At(_) => {
            let mut next: Vec<(i64, String)> =
                history.iter().filter(|(id, _)| *id < 53).cloned().collect();
            next.push((53, "PullRequestFilesViewed".into()));
            next.push((54, "ProjectionThreadsAutoSettleDisabledAt".into()));
            next.push((55, "OrchestrationV2".into()));
            if history.iter().any(|(id, _)| *id == 55) {
                next.push((56, "RemoveRedundantProjectionIndexes".into()));
            }
            Some(next)
        }
    }
}

/// Rewrites a preview ledger to the final ids, running the migrations the preview never had.
pub async fn reconcile_v2_preview_migration(
    conn: &mut SqliteConnection,
) -> StoreResult<Vec<(i64, String)>> {
    let mut tx = conn.begin().await.map_err(sql_error(OPERATION))?;
    let ledger: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'effect_sql_migrations'",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(sql_error(OPERATION))?;
    if ledger.is_none() {
        return Ok(Vec::new());
    }
    let history: Vec<(i64, String)> = sqlx::query_as(
        "SELECT migration_id, name FROM effect_sql_migrations WHERE migration_id >= 53",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(sql_error(OPERATION))?;
    let preview_id = match v2_preview_id(&history) {
        PreviewId::None => return Ok(Vec::new()),
        PreviewId::Invalid => {
            return Err(StoreError::migration(
                MigrationErrorKind::BadState,
                "Cannot upgrade V2 preview with unexpected later migrations.",
            ))
        }
        PreviewId::At(id) => id,
    };
    let mut executed = Vec::new();
    async {
        if preview_id == 53 {
            super::run_script(&mut tx, include_str!("sql/053_PullRequestFilesViewed.sql")).await?;
        }
        if !column_exists(&mut tx, "projection_threads", "auto_settle_disabled_at").await? {
            exec(&mut tx, "ALTER TABLE projection_threads ADD COLUMN auto_settle_disabled_at TEXT")
                .await?;
        }
        // Move the later entry first to avoid a primary-key collision.
        exec(&mut tx, "UPDATE effect_sql_migrations SET migration_id = 56 WHERE migration_id = 55 AND name = 'RemoveRedundantProjectionIndexes'").await?;
        sqlx::query("UPDATE effect_sql_migrations SET migration_id = 55 WHERE migration_id = ?1 AND name = 'OrchestrationV2'")
            .bind(preview_id)
            .execute(&mut *tx)
            .await?;
        if preview_id == 53 {
            exec(&mut tx, "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (53, 'PullRequestFilesViewed')").await?;
        }
        exec(&mut tx, "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (54, 'ProjectionThreadsAutoSettleDisabledAt')").await?;
        Ok::<_, sqlx::Error>(())
    }
    .await
    .map_err(sql_error(OPERATION))?;
    if preview_id == 53 {
        executed.push((53, "PullRequestFilesViewed".to_owned()));
    }
    executed.push((54, "ProjectionThreadsAutoSettleDisabledAt".to_owned()));
    tx.commit().await.map_err(sql_error(OPERATION))?;
    Ok(executed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[(i64, &str)]) -> Vec<(i64, String)> {
        rows.iter()
            .map(|(id, name)| (*id, (*name).to_owned()))
            .collect()
    }

    #[test]
    fn leaves_main_histories_untouched() {
        let history = rows(&[
            (52, "ProjectionThreadTitleState"),
            (53, "PullRequestFilesViewed"),
        ]);
        assert_eq!(
            reconciled_v2_preview_history(&history),
            Some(history.clone())
        );
    }

    #[test]
    fn rewrites_preview_53_and_54_histories() {
        assert_eq!(
            reconciled_v2_preview_history(&rows(&[(52, "X"), (53, "OrchestrationV2")])),
            Some(rows(&[
                (52, "X"),
                (53, "PullRequestFilesViewed"),
                (54, "ProjectionThreadsAutoSettleDisabledAt"),
                (55, "OrchestrationV2"),
            ]))
        );
        assert_eq!(
            reconciled_v2_preview_history(&rows(&[
                (53, "PullRequestFilesViewed"),
                (54, "OrchestrationV2"),
                (55, "RemoveRedundantProjectionIndexes"),
            ])),
            Some(rows(&[
                (53, "PullRequestFilesViewed"),
                (54, "ProjectionThreadsAutoSettleDisabledAt"),
                (55, "OrchestrationV2"),
                (56, "RemoveRedundantProjectionIndexes"),
            ]))
        );
    }

    #[test]
    fn rejects_previews_with_unexpected_later_migrations() {
        assert_eq!(
            reconciled_v2_preview_history(&rows(&[(53, "OrchestrationV2"), (54, "Other")])),
            None
        );
    }
}
