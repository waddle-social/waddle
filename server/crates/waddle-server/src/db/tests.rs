use super::{
    Database, DatabaseBackend, DatabaseConfig, DatabaseDriver, DatabaseError, DEFAULT_POOL_SIZE,
};

#[tokio::test]
async fn test_in_memory_database() {
    let db = Database::in_memory("test").await.unwrap();
    assert_eq!(db.name(), "test");
}

#[tokio::test]
async fn from_config_rejects_zero_main_pool_size() {
    let mut config = DatabaseConfig::new(DatabaseDriver::Sqlite, "sqlite::memory:");
    config.pool_size = 0;
    match Database::from_config("zero-main-pool", &config).await {
        Err(DatabaseError::PoolSizeZero { which: "main" }) => {}
        Err(other) => panic!("expected PoolSizeZero(main), got {other}"),
        Ok(_) => panic!("zero main pool size must be rejected"),
    }
}

// Postgres-gated: the control-plane CAS has no SQLite equivalent, so this
// is skipped unless `WADDLE_TEST_POSTGRES_URL` points at a Postgres —
// mirroring `clustering::lease`'s test convention.

#[tokio::test]
async fn test_health_check() {
    let db = Database::in_memory("test").await.unwrap();
    let healthy = db.health_check().await.unwrap();
    assert!(healthy);
}

#[tokio::test]
async fn test_execute_query() {
    let db = Database::in_memory("test").await.unwrap();

    db.execute("CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)")
        .await
        .unwrap();
    db.execute("INSERT INTO test (name) VALUES ('hello')")
        .await
        .unwrap();

    let conn = db.guard().await.unwrap();
    let mut rows = conn.query("SELECT * FROM test", ()).await.unwrap();
    let row = rows.next().await.unwrap().unwrap();
    let name: String = row.get(1).unwrap();
    assert_eq!(name, "hello");
}
