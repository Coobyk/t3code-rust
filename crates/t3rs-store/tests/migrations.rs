use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection};
use t3rs_store::migrations::{
    has_pending_migrations, migration_manifest, run_migrations, RunMigrationsOptions,
    BUILD_MIGRATION_HEAD,
};

async fn memory() -> SqliteConnection {
    SqliteConnectOptions::new()
        .in_memory(true)
        .connect()
        .await
        .unwrap()
}

#[test]
fn manifest_ids_are_contiguous_and_end_at_the_build_head() {
    let ids: Vec<i64> = migration_manifest().map(|(id, _)| id).collect();
    assert_eq!(ids, (1..=BUILD_MIGRATION_HEAD).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_fresh_database_migrates_to_head_and_is_then_current() {
    let mut conn = memory().await;
    assert!(has_pending_migrations(&mut conn).await.unwrap());
    let executed = run_migrations(&mut conn, RunMigrationsOptions::default())
        .await
        .unwrap();
    assert_eq!(executed.len() as i64, BUILD_MIGRATION_HEAD);
    assert!(!has_pending_migrations(&mut conn).await.unwrap());
    let again = run_migrations(&mut conn, RunMigrationsOptions::default())
        .await
        .unwrap();
    assert!(again.is_empty());
}

#[test]
fn the_migration_future_can_cross_threads() {
    fn assert_send<T: Send>(_: T) {}
    fn check(conn: &mut SqliteConnection) {
        assert_send(run_migrations(conn, RunMigrationsOptions::default()));
    }
    let _ = check;
}
