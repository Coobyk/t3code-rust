//! Ordered schema migrations.
//!
//! Ids and names match the upstream manifest so a database written by either implementation opens
//! in the other. The ledger table (`effect_sql_migrations`) is shared for the same reason.

mod custom;
mod manifest;
mod preview;
mod pull_request_key;
mod runner;
mod settlement_repair;
mod v2;

pub use manifest::MIGRATIONS;
pub use preview::{reconcile_v2_preview_migration, reconciled_v2_preview_history};
pub use runner::{
    database_migration_head, has_pending_migrations, recorded_migrations, run_migrations,
    skipped_v2_migrations, MigrationProgress, MigrationProgressState, RunMigrationsOptions,
    BUILD_MIGRATION_HEAD, DATABASE_MIGRATIONS_FINISHED_MESSAGE,
    DATABASE_MIGRATIONS_STARTED_MESSAGE, DATABASE_MIGRATION_PROGRESS_MESSAGE,
    FIRST_V2_MIGRATION_ID,
};

use futures::future::BoxFuture;
use sqlx::SqliteConnection;

/// Separates statements inside an embedded migration script.
const STATEMENT_BREAK: &str = "-- statement-break";

/// One schema change inside a table-driven migration.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Step {
    Exec(&'static str),
    /// Tolerates a failure, for columns an earlier build may already have added.
    ExecIgnoreError(&'static str),
    /// `ALTER TABLE .. ADD COLUMN` unless the column is already there.
    AddColumn {
        table: &'static str,
        column: &'static str,
        definition: &'static str,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum MigrationBody {
    /// Statements separated by [`STATEMENT_BREAK`].
    Script(&'static str),
    Steps(&'static [Step]),
    /// A data migration implemented in `custom::run`, keyed by migration id.
    Custom,
}

/// A row of the migration manifest.
#[derive(Clone, Copy)]
pub struct Migration {
    pub id: i64,
    pub name: &'static str,
    pub(crate) body: MigrationBody,
}

impl std::fmt::Debug for Migration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}_{}", self.id, self.name)
    }
}

/// `(id, name)` for every migration this build knows, in order.
pub fn migration_manifest() -> impl Iterator<Item = (i64, &'static str)> {
    MIGRATIONS
        .iter()
        .map(|migration| (migration.id, migration.name))
}

// The leaf helpers box their futures with one explicit lifetime. An `async fn` taking the
// connection and a borrowed string yields a future the compiler cannot prove `Send` for every
// lifetime (rust-lang/rust#110338), which would stop callers from spawning a migration run.
pub(crate) fn exec<'a>(
    conn: &'a mut SqliteConnection,
    sql: &'a str,
) -> BoxFuture<'a, Result<(), sqlx::Error>> {
    Box::pin(async move {
        sqlx::Executor::execute(&mut *conn, sqlx::raw_sql(sql))
            .await
            .map(|_| ())
    })
}

pub(crate) fn run_script<'a>(
    conn: &'a mut SqliteConnection,
    script: &'a str,
) -> BoxFuture<'a, Result<(), sqlx::Error>> {
    Box::pin(async move {
        for statement in script.split(STATEMENT_BREAK) {
            let statement = statement.trim();
            if !statement.is_empty() {
                exec(&mut *conn, statement).await?;
            }
        }
        Ok(())
    })
}

pub(crate) fn column_exists<'a>(
    conn: &'a mut SqliteConnection,
    table: &'a str,
    column: &'a str,
) -> BoxFuture<'a, Result<bool, sqlx::Error>> {
    Box::pin(async move {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")
                .bind(table)
                .bind(column)
                .fetch_optional(&mut *conn)
                .await?;
        Ok(found.is_some())
    })
}

pub(crate) fn object_exists<'a>(
    conn: &'a mut SqliteConnection,
    name: &'a str,
) -> BoxFuture<'a, Result<bool, sqlx::Error>> {
    Box::pin(async move {
        let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM sqlite_master WHERE name = ?1")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?;
        Ok(found.is_some())
    })
}

async fn run_steps(conn: &mut SqliteConnection, steps: &[Step]) -> Result<(), sqlx::Error> {
    for step in steps {
        match *step {
            Step::Exec(sql) => exec(conn, sql).await?,
            Step::ExecIgnoreError(sql) => {
                let _ = exec(conn, sql).await;
            }
            Step::AddColumn {
                table,
                column,
                definition,
            } => {
                if !column_exists(conn, table, column).await? {
                    exec(
                        conn,
                        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

impl Migration {
    pub(crate) async fn apply(&self, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
        match self.body {
            MigrationBody::Script(script) => run_script(conn, script).await,
            MigrationBody::Steps(steps) => run_steps(conn, steps).await,
            MigrationBody::Custom => custom::run(self.id, conn).await,
        }
    }
}
