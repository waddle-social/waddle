//! The migration runner over the deployment catalog: the initial v1 schema
//! (version 1) and the versions after it.

use super::{
    MigrationRunner, INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION,
    TENANT_SCOPED_EXTENSIONS_VERSION, TENANT_SCOPED_TUPLES_VERSION,
};
use crate::db::{migration_checksum, Database, DatabaseError, MigrationLedgerError};

type LedgerRow = (i64, String, Option<String>);

fn initial_row() -> LedgerRow {
    let initial = MigrationRunner::single()
        .migrations
        .into_iter()
        .find(|migration| migration.version == INITIAL_SCHEMA_VERSION)
        .expect("the catalog starts with v1");
    let checksum = migration_checksum(&initial);
    (INITIAL_SCHEMA_VERSION, initial.description, Some(checksum))
}

/// Every catalog entry as a run that applies it records it.
fn catalog_rows() -> Vec<LedgerRow> {
    MigrationRunner::single()
        .migrations
        .iter()
        .map(|migration| {
            (
                migration.version,
                migration.description.clone(),
                Some(migration_checksum(migration)),
            )
        })
        .collect()
}

/// The catalog's versions, in order.
fn catalog_versions() -> Vec<i64> {
    MigrationRunner::single()
        .migrations
        .iter()
        .map(|migration| migration.version)
        .collect()
}

async fn ledger(db: &Database) -> Vec<LedgerRow> {
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query(
            "SELECT version, description, checksum FROM _migrations ORDER BY version",
            (),
        )
        .await
        .expect("read the ledger");
    let mut ledger = Vec::new();
    while let Some(row) = rows.next().await.expect("ledger row") {
        ledger.push((
            row.get(0).expect("version"),
            row.get(1).expect("description"),
            row.get(2).expect("checksum"),
        ));
    }
    ledger
}

#[tokio::test]
async fn a_fresh_sqlite_database_is_built_from_v1() {
    let db = Database::in_memory("v1-fresh").await.expect("sqlite");
    let applied = MigrationRunner::single().run(&db).await.expect("migrate");
    assert_eq!(
        applied,
        vec![
            INITIAL_SCHEMA_VERSION,
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_eq!(applied, catalog_versions());
    assert_eq!(ledger(&db).await, catalog_rows());
    assert_eq!(ledger(&db).await.first(), Some(&initial_row()));
    let conn = db.guard().await.expect("guard");
    for table in [
        "users",
        "channels",
        "ingress_protocol_epoch",
        "sm_durable_sessions",
        "tenant_placement_leases",
        "xmpp_oauth_grants",
        "entity_caps",
    ] {
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
                crate::db_params![table],
            )
            .await
            .expect("look the table up");
        let found: i64 = rows
            .next()
            .await
            .expect("row")
            .expect("row")
            .get(0)
            .expect("count");
        assert_eq!(found, 1, "v1 creates {table}");
    }
    let mut rows = conn
        .query("SELECT id, epoch FROM ingress_protocol_epoch", ())
        .await
        .expect("read the epoch");
    let row = rows
        .next()
        .await
        .expect("row")
        .expect("the static epoch row");
    assert_eq!(
        (row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()),
        (1, 0)
    );
}

#[tokio::test]
async fn an_unrecorded_schema_is_refused_before_v1_runs() {
    let db = Database::in_memory("v1-unrecorded").await.expect("sqlite");
    db.guard()
        .await
        .expect("guard")
        .execute("CREATE TABLE users (id TEXT PRIMARY KEY)", ())
        .await
        .expect("create a table the runner did not record");
    let error = MigrationRunner::single()
        .run(&db)
        .await
        .expect_err("unrecorded");
    assert!(matches!(
        error,
        DatabaseError::MigrationLedger(MigrationLedgerError::SchemaWithoutLedger { ref table })
            if table == "users"
    ));
    // The refusal rolls back the transaction that created the ledger, so
    // the table the test created is the only one left.
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            (),
        )
        .await
        .expect("list tables");
    let mut tables = Vec::new();
    while let Some(row) = rows.next().await.expect("table row") {
        tables.push(row.get::<String>(0).expect("table name"));
    }
    assert_eq!(tables, vec!["users".to_string()]);
}

#[tokio::test]
async fn a_ledger_version_this_binary_does_not_know_is_refused() {
    let db = Database::in_memory("v1-unknown").await.expect("sqlite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    let newer = MigrationRunner::single()
        .latest_version()
        .expect("a catalog")
        + 1;
    db.guard()
        .await
        .expect("guard")
        .execute(
            "INSERT INTO _migrations (version, description, checksum) VALUES (?, ?, ?)",
            crate::db_params![newer, "from a newer release", "0".repeat(64)],
        )
        .await
        .expect("record a newer migration");
    let error = MigrationRunner::single().run(&db).await.expect_err("newer");
    assert!(matches!(
        error,
        DatabaseError::MigrationLedger(MigrationLedgerError::UnknownVersion { version, .. })
            if version == newer
    ));
}

#[tokio::test]
async fn single_runner_is_idempotent_with_a_stable_ledger() {
    let db = Database::in_memory("idempotent-migration-ledger")
        .await
        .unwrap();
    let runner = MigrationRunner::single();
    let first = runner.run(&db).await.unwrap();
    let count = migration_ledger_row_count(&db).await;
    assert!(!first.is_empty());
    assert!(runner.run(&db).await.unwrap().is_empty());
    assert_eq!(migration_ledger_row_count(&db).await, count);
}

async fn migration_ledger_row_count(db: &Database) -> i64 {
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query("SELECT COUNT(*) FROM _migrations", ())
        .await
        .expect("query migration ledger count");
    let row = rows
        .next()
        .await
        .expect("read migration ledger count")
        .expect("migration ledger count row");
    row.get(0).expect("decode migration ledger count")
}
