//! The tenant (Turso) backend of the db facade, opened from the baseline schema.

use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};

use super::{Database, DatabaseErrorKind};
use crate::db_params;

async fn tenant_database(dir: &std::path::Path) -> Database {
    let template = dir.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("build template");
    let path = dir.join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision tenant");
    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open tenant");
    Database::from_tenant_db("tenant-test", db)
}

async fn roster_count(db: &Database) -> i64 {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query("SELECT COUNT(*) FROM roster_items", ())
        .await
        .expect("count");
    rows.next()
        .await
        .expect("next")
        .expect("row")
        .get::<i64>(0)
        .expect("decode")
}

const INSERT: &str = "INSERT INTO roster_items (user_jid, contact_jid, name) VALUES (?, ?, ?)";

#[tokio::test]
async fn tenant_backend_runs_statements_and_decodes_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    assert!(db.schema_is_baseline());
    assert!(db.sqlite_pool().is_none());

    let conn = db.guard().await.expect("guard");
    let changed = conn
        .execute(INSERT, db_params!["a@x", "b@x", "Bee"])
        .await
        .expect("insert");
    assert_eq!(changed, 1);
    conn.execute(INSERT, db_params!["a@x", "c@x", None::<String>])
        .await
        .expect("insert null name");

    let mut rows = conn
        .query(
            "SELECT contact_jid, name, approved FROM roster_items \
             WHERE user_jid = ? ORDER BY contact_jid",
            db_params!["a@x"],
        )
        .await
        .expect("select");
    let first = rows.next().await.expect("next").expect("row");
    assert_eq!(first.get::<String>(0).unwrap(), "b@x");
    assert_eq!(first.get::<Option<String>>(1).unwrap(), Some("Bee".into()));
    let second = rows.next().await.expect("next").expect("row");
    assert_eq!(second.get::<Option<String>>(1).unwrap(), None);
    assert!(rows.next().await.expect("next").is_none());
    assert!(db.health_check().await.expect("health"));
}

#[tokio::test]
async fn tenant_transaction_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;

    let mut tx = db.begin_immediate().await.expect("begin");
    tx.execute(INSERT, db_params!["a@x", "b@x", "Bee"])
        .await
        .expect("insert");
    let mut rows = tx
        .query("SELECT COUNT(*) FROM roster_items", ())
        .await
        .expect("count in tx");
    assert_eq!(
        rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
        1
    );
    tx.commit().await.expect("commit");

    assert_eq!(roster_count(&db).await, 1);
}

#[tokio::test]
async fn tenant_transaction_rolls_back_on_drop_and_explicitly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;

    {
        let mut tx = db.begin().await.expect("begin");
        tx.execute(INSERT, db_params!["a@x", "b@x", "Bee"])
            .await
            .expect("insert");
    }
    // The dropped transaction released the single writer and wrote nothing.
    assert_eq!(roster_count(&db).await, 0);

    let mut tx = db.begin().await.expect("begin");
    tx.execute(INSERT, db_params!["a@x", "b@x", "Bee"])
        .await
        .expect("insert");
    tx.rollback().await.expect("rollback");
    assert_eq!(roster_count(&db).await, 0);
}

#[tokio::test]
async fn tenant_constraint_error_is_classified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = tenant_database(dir.path()).await;
    let conn = db.guard().await.expect("guard");
    conn.execute(INSERT, db_params!["a@x", "b@x", "Bee"])
        .await
        .expect("insert");
    let error = conn
        .execute(INSERT, db_params!["a@x", "b@x", "Dup"])
        .await
        .expect_err("duplicate must violate UNIQUE");
    assert_eq!(error.kind(), DatabaseErrorKind::Constraint, "{error:?}");

    let error = conn
        .query("SELECT * FROM no_such_table", ())
        .await
        .map(|_| ())
        .expect_err("missing table");
    assert_eq!(error.kind(), DatabaseErrorKind::Sql, "{error:?}");
}

#[tokio::test]
async fn sqlite_backend_is_not_baseline_and_classifies_constraints() {
    let db = Database::in_memory("sqlite-kind").await.expect("open");
    assert!(!db.schema_is_baseline());
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .await
        .expect("create");
    db.execute("INSERT INTO t (id) VALUES (1)")
        .await
        .expect("insert");
    let error = db
        .execute("INSERT INTO t (id) VALUES (1)")
        .await
        .expect_err("duplicate");
    assert_eq!(error.kind(), DatabaseErrorKind::Constraint);
}
