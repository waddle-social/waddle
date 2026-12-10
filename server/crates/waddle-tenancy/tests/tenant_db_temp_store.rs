//! Statements that need ephemeral tables never touch the temporary directory.
//!
//! Its own test binary: it points the process's `TMPDIR` at a path that does
//! not exist, so any attempt to create a temporary file fails the statement.

use tempfile::TempDir;
use waddle_tenancy::tenant_db::{TenantDb, TenantDbError, TenantDbOptions};
use waddle_tenancy::tenant_params;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ephemeral_tables_stay_out_of_the_temporary_directory() {
    let dir = TempDir::new().expect("tempdir");
    std::env::set_var("TMPDIR", dir.path().join("does-not-exist"));

    let db = TenantDb::open(dir.path().join("t.db"), TenantDbOptions::default())
        .await
        .expect("open");
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL, n INTEGER NOT NULL)",
        tenant_params![],
    )
    .await
    .expect("create");

    // On the writer: a two-pass update and an insert from a sorted, distinct
    // select both use ephemeral storage.
    db.transaction(|tx| {
        for n in 0..50_i64 {
            tx.execute(
                "INSERT INTO t (v, n) VALUES (?1, ?2)",
                tenant_params![format!("v{}", n % 7), n],
            )?;
        }
        tx.execute("UPDATE t SET n = n + 100 WHERE n >= 0", tenant_params![])?;
        tx.execute(
            "INSERT INTO t (v, n) SELECT DISTINCT v, 0 FROM t ORDER BY v DESC",
            tenant_params![],
        )?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("writer statements");

    // On a read connection: IN list, DISTINCT, GROUP BY and ORDER BY.
    for _ in 0..4 {
        let rows = db
            .query(
                "SELECT DISTINCT v, count(*) FROM t WHERE n IN (0, 100, 101, 102, 149) \
                 OR v IN (SELECT v FROM t WHERE n = 0) GROUP BY v ORDER BY v DESC",
                tenant_params![],
            )
            .await
            .expect("reader statement");
        assert_eq!(rows.len(), 7);
    }
}
