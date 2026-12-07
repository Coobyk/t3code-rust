//! Runs the manifest against a connection, one transaction per migration.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqliteConnection};

use super::preview::reconcile_v2_preview_migration;
use super::{Migration, MIGRATIONS};
use crate::error::{sql_error, MigrationErrorKind, StoreError, StoreResult};

pub const FIRST_V2_MIGRATION_ID: i64 = 55;

/// Log lines the desktop shell watches for while it waits past its readiness budget.
pub const DATABASE_MIGRATIONS_STARTED_MESSAGE: &str = "Running database migrations";
pub const DATABASE_MIGRATION_PROGRESS_MESSAGE: &str = "Running database migration";
pub const DATABASE_MIGRATIONS_FINISHED_MESSAGE: &str = "Database migrations finished";

/// Highest migration id this build knows.
pub const BUILD_MIGRATION_HEAD: i64 = 133;

const LEDGER_TABLE_SQL: &str = "
    CREATE TABLE IF NOT EXISTS effect_sql_migrations (
      migration_id integer PRIMARY KEY NOT NULL,
      created_at datetime NOT NULL DEFAULT current_timestamp,
      name VARCHAR(255) NOT NULL
    )
";

/// Position inside the pending migrations, for a startup progress display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationProgressState {
    pub current: usize,
    pub total: usize,
}

/// Shared cell the runner updates while migrations execute; `None` when idle.
#[derive(Debug, Clone, Default)]
pub struct MigrationProgress(Arc<Mutex<Option<MigrationProgressState>>>);

impl MigrationProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<MigrationProgressState> {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set(&self, state: Option<MigrationProgressState>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunMigrationsOptions {
    /// Stop after this migration id (inclusive). Used by tests that stage older schemas.
    pub to_migration_inclusive: Option<i64>,
    pub progress: Option<MigrationProgress>,
}

async fn ledger_exists(conn: &mut SqliteConnection) -> Result<bool, sqlx::Error> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'effect_sql_migrations'",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

async fn recorded(conn: &mut SqliteConnection) -> Result<Vec<(i64, String)>, sqlx::Error> {
    sqlx::query_as("SELECT migration_id, name FROM effect_sql_migrations ORDER BY migration_id")
        .fetch_all(&mut *conn)
        .await
}

/// Manifest entries at or after the V2 boundary that the recorded history would skip: the
/// migrator runs only ids above the highest recorded one, whatever the names say.
pub fn skipped_v2_migrations(recorded: &[(i64, String)], through_id: Option<i64>) -> Vec<String> {
    let latest_recorded_id = recorded.iter().map(|(id, _)| *id).max().unwrap_or(0).max(0);
    let recorded_names: HashMap<i64, &str> = recorded
        .iter()
        .map(|(id, name)| (*id, name.as_str()))
        .collect();
    MIGRATIONS
        .iter()
        .filter(|migration| {
            migration.id >= FIRST_V2_MIGRATION_ID
                && migration.id <= latest_recorded_id
                && through_id.is_none_or(|through| migration.id <= through)
        })
        .filter_map(|migration| {
            let recorded_name = recorded_names.get(&migration.id).copied();
            (recorded_name != Some(migration.name)).then(|| {
                format!(
                    "{}_{} (recorded: {})",
                    migration.id,
                    migration.name,
                    recorded_name.unwrap_or("nothing")
                )
            })
        })
        .collect()
}

async fn assert_v2_migrations_can_run(
    conn: &mut SqliteConnection,
    through_id: Option<i64>,
) -> StoreResult<()> {
    let operation = "Migrations.assertV2MigrationsCanRun";
    if !ledger_exists(conn).await.map_err(sql_error(operation))? {
        return Ok(());
    }
    let rows = recorded(conn).await.map_err(sql_error(operation))?;
    let skipped = skipped_v2_migrations(&rows, through_id);
    if skipped.is_empty() {
        return Ok(());
    }
    let latest_recorded_id = rows.iter().map(|(id, _)| *id).max().unwrap_or(0).max(0);
    Err(StoreError::migration(
        MigrationErrorKind::BadState,
        format!(
            "This database's migration history would skip required schema migrations: {}. The migrator skips every id up to the highest recorded id ({latest_recorded_id}), regardless of name. It was probably written by a different build. Start the build that wrote it, or report this migration history so an upgrade path can be added.",
            skipped.join(", ")
        ),
    ))
}

/// Mirrors the runner: only ids above the highest recorded run, plus the V2-preview reconciliation.
pub async fn has_pending_migrations(conn: &mut SqliteConnection) -> StoreResult<bool> {
    let operation = "Migrations.hasPendingMigrations";
    if !ledger_exists(conn).await.map_err(sql_error(operation))? {
        return Ok(true);
    }
    let (latest_id, preview_rows): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT MAX(migration_id), SUM(name = 'OrchestrationV2' AND migration_id IN (53, 54))
         FROM effect_sql_migrations",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(sql_error(operation))?;
    Ok(latest_id.unwrap_or(0) < BUILD_MIGRATION_HEAD || preview_rows.unwrap_or(0) > 0)
}

async fn apply_one(conn: &mut SqliteConnection, migration: &Migration) -> StoreResult<()> {
    let operation = "Migrations.run";
    let mut tx = conn.begin().await.map_err(sql_error(operation))?;
    migration.apply(&mut tx).await.map_err(|source| {
        StoreError::migration(
            MigrationErrorKind::Failed,
            format!(
                "Migration {}_{} failed: {}",
                migration.id,
                migration.name,
                crate::error::sqlite_condition(&source).unwrap_or_else(|| source.to_string())
            ),
        )
    })?;
    sqlx::query("INSERT INTO effect_sql_migrations (migration_id, name) VALUES (?1, ?2)")
        .bind(migration.id)
        .bind(migration.name)
        .execute(&mut *tx)
        .await
        .map_err(sql_error(operation))?;
    tx.commit().await.map_err(sql_error(operation))
}

/// Applies every pending migration and returns the `(id, name)` pairs that ran.
///
/// One transaction per migration: an index build on a large database can take minutes, and a
/// restart then resumes after the last finished migration instead of rolling all of them back.
pub async fn run_migrations(
    conn: &mut SqliteConnection,
    options: RunMigrationsOptions,
) -> StoreResult<Vec<(i64, String)>> {
    let operation = "Migrations.run";
    let through = options.to_migration_inclusive;
    let has_pending = has_pending_migrations(conn).await?;
    if has_pending {
        tracing::info!("{DATABASE_MIGRATIONS_STARTED_MESSAGE}");
    }
    let includes_v2 = through.is_none_or(|id| id >= FIRST_V2_MIGRATION_ID);
    // The reconcile takes the write lock; CLI startup must not contend with the server for a no-op.
    let mut executed: Vec<(i64, String)> = if includes_v2 && has_pending {
        reconcile_v2_preview_migration(conn).await?
    } else {
        Vec::new()
    };
    if includes_v2 {
        assert_v2_migrations_can_run(conn, through).await?;
    }
    let latest_recorded_id = if ledger_exists(conn).await.map_err(sql_error(operation))? {
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(migration_id) FROM effect_sql_migrations")
            .fetch_one(&mut *conn)
            .await
            .map_err(sql_error(operation))?
            .unwrap_or(0)
    } else {
        0
    };
    let pending: Vec<&Migration> = MIGRATIONS
        .iter()
        .filter(|migration| {
            migration.id > latest_recorded_id && through.is_none_or(|id| migration.id <= id)
        })
        .collect();
    super::exec(&mut *conn, LEDGER_TABLE_SQL)
        .await
        .map_err(sql_error(operation))?;

    let mut outcome = Ok(());
    for (index, migration) in pending.iter().enumerate() {
        if let Some(progress) = &options.progress {
            progress.set(Some(MigrationProgressState {
                current: index + 1,
                total: pending.len(),
            }));
        }
        if latest_recorded_id > 0 {
            tracing::info!(
                migration = %format!("{}_{}", migration.id, migration.name),
                progress = %format!("{} of {}", index + 1, pending.len()),
                "{DATABASE_MIGRATION_PROGRESS_MESSAGE} ({} of {})",
                index + 1,
                pending.len()
            );
        }
        if let Err(error) = apply_one(conn, migration).await {
            outcome = Err(error);
            break;
        }
        executed.push((migration.id, migration.name.to_owned()));
    }
    if let Some(progress) = &options.progress {
        progress.set(None);
    }
    outcome?;

    if executed.is_empty() {
        tracing::debug!("Database schema is current");
    } else {
        let migrations: Vec<String> = executed
            .iter()
            .map(|(id, name)| format!("{id}_{name}"))
            .collect();
        tracing::info!(?migrations, "{DATABASE_MIGRATIONS_FINISHED_MESSAGE}");
    }

    let manifest_names: HashMap<i64, &str> = MIGRATIONS
        .iter()
        .map(|migration| (migration.id, migration.name))
        .collect();
    let divergent: Vec<String> = recorded(conn)
        .await
        .map_err(sql_error(operation))?
        .into_iter()
        .filter_map(|(id, name)| match manifest_names.get(&id) {
            None => Some(format!("{id}:{name} (unknown to this build)")),
            Some(expected) if *expected == name => None,
            Some(expected) => Some(format!("{id}:{name} (this build: {expected})")),
        })
        .collect();
    if !divergent.is_empty() {
        tracing::warn!(
            ?divergent,
            "Database migration history diverges from this build; recorded migration ids are skipped, not reconciled by name."
        );
    }
    Ok(executed)
}

/// Migrations the database records, read-only. A missing or new database records none; one that
/// exists but cannot be read is `None`, since its history is unknown.
pub async fn recorded_migrations(database_path: &Path) -> Option<Vec<(i64, String)>> {
    let options = SqliteConnectOptions::new()
        .filename(database_path)
        .read_only(true);
    let mut conn = match options.connect().await {
        Ok(conn) => conn,
        Err(_) => {
            return if database_path.exists() {
                None
            } else {
                Some(Vec::new())
            }
        }
    };
    let result = async {
        if !ledger_exists(&mut conn).await? {
            return Ok::<_, sqlx::Error>(Vec::new());
        }
        recorded(&mut conn).await
    }
    .await;
    // A read-only handle has nothing to flush; the result above already stands.
    let _ = conn.close().await;
    result.ok()
}

/// Highest migration the database holds once this build's startup migrations have run. A newer
/// build may have recorded more than this build knows. `None` when the database is unreadable.
pub async fn database_migration_head(database_path: &Path) -> Option<i64> {
    let recorded = recorded_migrations(database_path).await?;
    Some(
        recorded
            .iter()
            .map(|(id, _)| *id)
            .fold(BUILD_MIGRATION_HEAD, i64::max),
    )
}
