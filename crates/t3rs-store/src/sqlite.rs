//! The SQLite runtime: connection setup, pragmas, and the writer/reader pair.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection};
use tokio::sync::{Mutex, MutexGuard};

use crate::error::{sql_error, sqlite_primary_code, StoreError, StoreResult};
use crate::migrations::{self, exec, RunMigrationsOptions};

const WAL_SIZE_LIMIT_BYTES: u64 = 128 * 1024 * 1024;
const BUSY_TIMEOUT_MS: u64 = 5000;

// SQLITE_CORRUPT and SQLITE_NOTADB.
const DAMAGED_SQLITE_CODES: [i64; 2] = [11, 26];

fn map_open_error<'a>(
    path: &'a Path,
    operation: &'static str,
) -> impl FnOnce(sqlx::Error) -> StoreError + 'a {
    move |source| {
        if sqlite_primary_code(&source).is_some_and(|code| DAMAGED_SQLITE_CODES.contains(&code)) {
            StoreError::DamagedDatabase {
                message: format!(
                    "The T3 Code database at {} is damaged or is not a SQLite database, so T3 Code cannot start. To recover, quit T3 Code, then move that file and any -wal and -shm files next to it out of the folder, or replace them with a backup. T3 Code creates a new database on the next start.",
                    path.display()
                ),
                source,
            }
        } else {
            StoreError::sql(operation, source)
        }
    }
}

/// Applies the connection pragmas every writer runs with.
pub async fn apply_pragmas(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    // CLI and server write from separate processes; wait rather than fail with SQLITE_BUSY.
    exec(conn, &format!("PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}")).await?;
    exec(conn, "PRAGMA foreign_keys = ON").await?;
    // Existing databases need an offline VACUUM to add pointer maps for this mode.
    let tables: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'")
        .fetch_one(&mut *conn)
        .await?;
    if tables == 0 {
        exec(conn, "PRAGMA auto_vacuum = INCREMENTAL").await?;
    }
    exec(conn, "PRAGMA journal_mode = WAL").await?;
    // FULL fsyncs every event commit; NORMAL syncs only at WAL checkpoints. App crashes lose
    // nothing; OS crashes or power loss can roll back post-checkpoint commits without corruption.
    exec(conn, "PRAGMA synchronous = NORMAL").await?;
    // macOS fsync misses drive caches; F_FULLFSYNC flushes them at checkpoints and is ignored elsewhere.
    exec(conn, "PRAGMA checkpoint_fullfsync = ON").await?;
    // Keep statement journals and sort spills off the disk.
    exec(conn, "PRAGMA temp_store = MEMORY").await?;
    // PASSIVE checkpoints retain peak WAL size until the last connection closes.
    exec(
        conn,
        &format!("PRAGMA journal_size_limit = {WAL_SIZE_LIMIT_BYTES}"),
    )
    .await
}

// Collecting stats scans every page, and stale small-table stats cause scans after growth; use
// indexes by default. Connections cache stats; reload after deleting them.
async fn clear_planner_stats(conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
    let stats: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM sqlite_schema WHERE name = 'sqlite_stat1'")
            .fetch_optional(&mut *conn)
            .await?;
    if stats.is_some() {
        exec(conn, "DELETE FROM sqlite_stat1").await?;
        exec(conn, "ANALYZE sqlite_schema").await?;
    }
    Ok(())
}

/// How [`Database::open`] treats pending migrations.
#[derive(Debug, Clone, Default)]
pub enum MigrationMode {
    /// Run every pending migration. The server, which owns the database, opens this way.
    #[default]
    Run,
    /// Leave the schema alone. A CLI process opens this way, checks
    /// [`Database::has_pending_migrations`], takes the server ownership lock, then calls
    /// [`Database::migrate`]; migrating behind the owner would change the schema it runs on.
    Defer,
}

#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    pub migrations: MigrationMode,
    pub progress: Option<migrations::MigrationProgress>,
}

/// One writer connection and one read-only reader over the same database file.
///
/// SQLite allows a single writer, so writes serialize on the writer mutex; a transaction holds
/// the guard for its whole duration. Reads that do not need to see uncommitted state go to the
/// reader, so a slow write does not freeze every client.
#[derive(Clone)]
pub struct Database {
    writer: Arc<Mutex<SqliteConnection>>,
    reader: Option<Arc<Mutex<SqliteConnection>>>,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Database {
    /// Opens (creating if needed) the database at `path`.
    pub async fn open(path: impl AsRef<Path>, options: OpenOptions) -> StoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut writer = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .connect()
            .await
            .map_err(map_open_error(path, "Sqlite.open"))?;
        Self::setup(&mut writer, &options)
            .await
            .map_err(|error| match error {
                StoreError::Sql {
                    source: Some(source),
                    operation,
                    ..
                } => map_open_error(path, "Sqlite.setup")(source).rename_operation(operation),
                other => other,
            })?;
        let mut reader = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .connect()
            .await
            .map_err(map_open_error(path, "Sqlite.openReader"))?;
        async {
            exec(
                &mut reader,
                &format!("PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}"),
            )
            .await?;
            exec(&mut reader, "PRAGMA temp_store = MEMORY").await
        }
        .await
        .map_err(sql_error("Sqlite.openReader"))?;
        Ok(Self {
            writer: Arc::new(Mutex::new(writer)),
            reader: Some(Arc::new(Mutex::new(reader))),
            path: Some(path.to_owned()),
        })
    }

    /// Opens a private in-memory database, fully migrated. Reads share the writer connection.
    pub async fn open_memory() -> StoreResult<Self> {
        let mut writer = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(sql_error("Sqlite.open"))?
            .connect()
            .await
            .map_err(sql_error("Sqlite.open"))?;
        Self::setup(&mut writer, &OpenOptions::default()).await?;
        Ok(Self {
            writer: Arc::new(Mutex::new(writer)),
            reader: None,
            path: None,
        })
    }

    async fn setup(conn: &mut SqliteConnection, options: &OpenOptions) -> StoreResult<()> {
        apply_pragmas(conn)
            .await
            .map_err(sql_error("Sqlite.setup"))?;
        if matches!(options.migrations, MigrationMode::Run) {
            migrations::run_migrations(
                conn,
                RunMigrationsOptions {
                    to_migration_inclusive: None,
                    progress: options.progress.clone(),
                },
            )
            .await?;
        }
        clear_planner_stats(conn)
            .await
            .map_err(sql_error("Sqlite.setup"))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The writer connection. Hold the guard for the length of a transaction.
    pub async fn writer(&self) -> MutexGuard<'_, SqliteConnection> {
        self.writer.lock().await
    }

    /// A connection for reads that need only committed state.
    pub async fn reader(&self) -> MutexGuard<'_, SqliteConnection> {
        match &self.reader {
            Some(reader) => reader.lock().await,
            None => self.writer.lock().await,
        }
    }

    pub async fn has_pending_migrations(&self) -> StoreResult<bool> {
        migrations::has_pending_migrations(&mut *self.writer().await).await
    }

    /// Runs pending migrations; for callers that opened with [`MigrationMode::Defer`].
    pub async fn migrate(&self) -> StoreResult<Vec<(i64, String)>> {
        let mut conn = self.writer().await;
        let executed =
            migrations::run_migrations(&mut conn, RunMigrationsOptions::default()).await?;
        clear_planner_stats(&mut conn)
            .await
            .map_err(sql_error("Sqlite.setup"))?;
        Ok(executed)
    }
}

impl StoreError {
    fn rename_operation(mut self, name: String) -> Self {
        if let Self::Sql { operation, .. } = &mut self {
            *operation = name;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_file_database_gets_the_runtime_pragmas_and_a_read_only_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.sqlite");
        let db = Database::open(&path, OpenOptions::default()).await.unwrap();
        {
            let mut writer = db.writer().await;
            let pragma = |name: &'static str| format!("PRAGMA {name}");
            let journal: String = sqlx::query_scalar(&pragma("journal_mode"))
                .fetch_one(&mut *writer)
                .await
                .unwrap();
            assert_eq!(journal, "wal");
            for (name, expected) in [
                ("foreign_keys", 1_i64),
                ("synchronous", 1),
                ("auto_vacuum", 2),
                ("temp_store", 2),
                ("checkpoint_fullfsync", 1),
                ("busy_timeout", 5000),
                ("journal_size_limit", 128 * 1024 * 1024),
            ] {
                let value: i64 = sqlx::query_scalar(&pragma(name))
                    .fetch_one(&mut *writer)
                    .await
                    .unwrap();
                assert_eq!(value, expected, "{name}");
            }
        }
        assert!(!db.has_pending_migrations().await.unwrap());
        let mut reader = db.reader().await;
        let error = sqlx::query("DELETE FROM orchestration_events")
            .execute(&mut *reader)
            .await;
        assert!(error.is_err(), "the reader must be read-only");
    }

    #[tokio::test]
    async fn deferred_migrations_leave_the_schema_alone_until_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let options = OpenOptions {
            migrations: MigrationMode::Defer,
            progress: None,
        };
        let db = Database::open(&path, options).await.unwrap();
        assert!(db.has_pending_migrations().await.unwrap());
        assert_eq!(
            db.migrate().await.unwrap().len() as i64,
            migrations::BUILD_MIGRATION_HEAD
        );
        assert!(!db.has_pending_migrations().await.unwrap());
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_database_reports_damage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        std::fs::write(&path, vec![b'x'; 8192]).unwrap();
        let error = Database::open(&path, OpenOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::DamagedDatabase { .. }),
            "{error:?}"
        );
    }
}
