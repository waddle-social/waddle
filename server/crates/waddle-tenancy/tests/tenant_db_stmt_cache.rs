//! Prepared-statement reuse on the tenant database owner threads.
//!
//! Every statement here runs several times: the admission policy only hands a
//! statement to turso's per-connection cache from its second execution, so a
//! single run never exercises reuse.

use tempfile::TempDir;
use waddle_tenancy::tenant_db::{TenantDb, TenantDbError, TenantDbOptions, TxMode, Value};
use waddle_tenancy::tenant_params;

async fn open(dir: &TempDir, readers: usize) -> TenantDb {
    let mut opts = TenantDbOptions::default();
    opts.read_connections = readers;
    let db = TenantDb::open(dir.path().join("c.db"), opts)
        .await
        .expect("open");
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, n INTEGER NOT NULL DEFAULT 0)",
        tenant_params![],
    )
    .await
    .expect("create");
    db.execute(
        "CREATE TABLE u (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
        tenant_params![],
    )
    .await
    .expect("create u");
    db
}

async fn text_of(db: &TenantDb, id: i64) -> Option<String> {
    let rows = db
        .query("SELECT v FROM t WHERE id = ?1", tenant_params![id])
        .await
        .expect("select");
    rows.first().map(|r| r.text(0).expect("text").to_owned())
}

/// Run `body` against both topologies: all work on the writer thread, and
/// reads on separate reader connections.
macro_rules! both_topologies {
    ($name:ident, $body:expr) => {
        #[tokio::test]
        async fn $name() {
            for readers in [0usize, 2] {
                let dir = TempDir::new().expect("tmp");
                let db = open(&dir, readers).await;
                $body(db, readers).await;
            }
        }
    };
}

both_topologies!(
    repeated_statements_return_correct_results,
    |db: TenantDb, _r: usize| async move {
        for i in 1..=20_i64 {
            let n = db
                .execute(
                    "INSERT INTO t (id, v) VALUES (?1, ?2)",
                    tenant_params![i, format!("v{i}")],
                )
                .await
                .expect("insert");
            assert_eq!(n, 1);
            assert_eq!(
                text_of(&db, i).await.as_deref(),
                Some(format!("v{i}").as_str())
            );
            assert_eq!(text_of(&db, i + 1000).await, None);
        }
        let n = db
            .execute(
                "UPDATE t SET n = n + ?1 WHERE id <= ?2",
                tenant_params![1_i64, 5_i64],
            )
            .await
            .expect("update");
        assert_eq!(n, 5);
        let n = db
            .execute(
                "UPDATE t SET n = n + ?1 WHERE id <= ?2",
                tenant_params![1_i64, 10_i64],
            )
            .await
            .expect("update");
        assert_eq!(n, 10);
        let n = db
            .execute(
                "UPDATE t SET n = n + ?1 WHERE id <= ?2",
                tenant_params![1_i64, 0_i64],
            )
            .await
            .expect("update");
        assert_eq!(n, 0);
        let rows = db
            .query("SELECT n FROM t WHERE id = ?1", tenant_params![3_i64])
            .await
            .expect("n");
        assert_eq!(rows[0].i64(0).expect("n"), 2);
    }
);

both_topologies!(
    statements_are_reusable_after_errors,
    |db: TenantDb, _r: usize| async move {
        let insert = "INSERT INTO u (id, name) VALUES (?1, ?2)";
        for round in 0..4_i64 {
            db.execute(insert, tenant_params![round * 10, "dup"])
                .await
                .map(|_| ())
                .or_else(|e| {
                    assert!(matches!(e, TenantDbError::Constraint(_)), "{e:?}");
                    Ok::<_, ()>(())
                })
                .expect("first insert or constraint");
            let err = db
                .execute(insert, tenant_params![round * 10 + 1, "dup"])
                .await
                .expect_err("unique violation");
            assert!(matches!(err, TenantDbError::Constraint(_)), "{err:?}");
            let err = db
                .execute(insert, tenant_params![round * 10 + 2, Value::Null])
                .await
                .expect_err("not null violation");
            assert!(matches!(err, TenantDbError::Constraint(_)), "{err:?}");
            db.execute(insert, tenant_params![round * 10 + 3, format!("ok{round}")])
                .await
                .expect("the same statement still works after errors");
        }
        let rows = db
            .query("SELECT count(*) FROM u", tenant_params![])
            .await
            .expect("count");
        assert_eq!(rows[0].i64(0).expect("n"), 5);
        // A statement that fails to prepare is not cached and does not poison reuse.
        for _ in 0..3 {
            let err = db
                .execute("INSERT INTO missing VALUES (1)", tenant_params![])
                .await
                .expect_err("bad sql");
            assert!(matches!(err, TenantDbError::Sql(_)), "{err:?}");
        }
    }
);

both_topologies!(
    reuse_after_rollback_and_interactive_transactions,
    |db: TenantDb, _r: usize| async move {
        let insert = "INSERT INTO t (id, v) VALUES (?1, ?2)";
        for i in 0..4_i64 {
            let mut tx = db.begin(TxMode::Write).await.expect("begin");
            tx.execute(insert, tenant_params![i, "rolled"])
                .await
                .expect("insert");
            let seen = tx
                .query("SELECT count(*) FROM t", tenant_params![])
                .await
                .expect("count");
            assert_eq!(seen[0].i64(0).expect("n"), 1);
            tx.rollback().await.expect("rollback");
            assert_eq!(text_of(&db, i).await, None);
        }
        for i in 0..4_i64 {
            let mut tx = db.begin(TxMode::Write).await.expect("begin");
            tx.execute(insert, tenant_params![i, format!("kept{i}")])
                .await
                .expect("insert");
            // A failed statement inside the transaction, then reuse of the same SQL.
            let err = tx
                .execute(insert, tenant_params![i, "dup pk"])
                .await
                .expect_err("pk conflict");
            assert!(matches!(err, TenantDbError::Constraint(_)), "{err:?}");
            tx.commit().await.expect("commit");
            assert_eq!(text_of(&db, i).await, Some(format!("kept{i}")));
        }
    }
);

both_topologies!(
    closure_transactions_reuse_statements,
    |db: TenantDb, _r: usize| async move {
        for i in 0..5_i64 {
            let out: Result<i64, TenantDbError> = db
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO t (id, v) VALUES (?1, ?2)",
                        tenant_params![i, "x"],
                    )?;
                    let rows = tx.query("SELECT count(*) FROM t", tenant_params![])?;
                    rows[0].i64(0)
                })
                .await;
            assert_eq!(out.expect("tx"), i + 1);
            let failed: Result<(), TenantDbError> = db
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO t (id, v) VALUES (?1, ?2)",
                        tenant_params![100 + i, "gone"],
                    )?;
                    Err(TenantDbError::TransactionEnded)
                })
                .await;
            assert!(failed.is_err());
            assert_eq!(text_of(&db, 100 + i).await, None);
        }
    }
);

both_topologies!(
    error_mid_iteration_does_not_poison_reuse,
    |db: TenantDb, _r: usize| async move {
        for (id, n) in [(1_i64, 1_i64), (2, 2), (3, i64::MIN), (4, 4)] {
            db.execute(
                "INSERT INTO t (id, n) VALUES (?1, ?2)",
                tenant_params![id, n],
            )
            .await
            .expect("insert");
        }
        // abs(i64::MIN) overflows: the query fails on its third row, with a
        // result set that was neither drained nor finished.
        let sql = "SELECT abs(n) FROM t ORDER BY id";
        for _ in 0..4 {
            let err = db
                .query(sql, tenant_params![])
                .await
                .expect_err("overflow mid-iteration");
            assert!(matches!(err, TenantDbError::Sql(_)), "{err:?}");
            let mut tx = db.begin(TxMode::Write).await.expect("begin");
            assert!(tx.query(sql, tenant_params![]).await.is_err());
            tx.rollback().await.expect("rollback");
        }
        db.execute("UPDATE t SET n = 3 WHERE id = ?1", tenant_params![3_i64])
            .await
            .expect("fix");
        for _ in 0..4 {
            let rows = db.query(sql, tenant_params![]).await.expect("now succeeds");
            let got: Vec<i64> = rows.iter().map(|r| r.i64(0).expect("n")).collect();
            assert_eq!(got, vec![1, 2, 3, 4]);
        }
    }
);

both_topologies!(
    statements_survive_ddl_and_schema_changes,
    |db: TenantDb, readers: usize| async move {
        for i in 0..4_i64 {
            db.execute("INSERT INTO t (id, v) VALUES (?1, 'a')", tenant_params![i])
                .await
                .expect("insert");
        }
        let select_all = "SELECT * FROM t WHERE id = ?1";
        let width = |rows: &[waddle_tenancy::tenant_db::Row]| rows[0].len();
        for _ in 0..4 {
            let rows = db
                .query(select_all, tenant_params![1_i64])
                .await
                .expect("sel");
            assert_eq!(width(&rows), 3);
        }
        db.execute(
            "ALTER TABLE t ADD COLUMN extra TEXT DEFAULT 'e'",
            tenant_params![],
        )
        .await
        .expect("alter");
        // The writer may need a moment to publish the schema to readers' view; a
        // reader begins a fresh read on every call, so the first query after the
        // DDL commit already sees it.
        for _ in 0..4 {
            let rows = db
                .query(select_all, tenant_params![1_i64])
                .await
                .expect("sel");
            assert_eq!(width(&rows), 4, "readers={readers}: stale cached program");
            assert_eq!(rows[0].text(3).expect("extra"), "e");
        }
        for i in 10..14_i64 {
            db.execute(
                "INSERT INTO t (id, v, extra) VALUES (?1, 'b', 'z')",
                tenant_params![i],
            )
            .await
            .expect("insert with new column");
            db.execute(
                "INSERT INTO t (id, v, extra) VALUES (?1, 'b', 'z')",
                tenant_params![i + 100],
            )
            .await
            .expect("insert with new column again");
        }
        db.execute("CREATE INDEX t_v ON t (v)", tenant_params![])
            .await
            .expect("index");
        for _ in 0..4 {
            let rows = db
                .query("SELECT count(*) FROM t WHERE v = ?1", tenant_params!["b"])
                .await
                .expect("count");
            assert_eq!(rows[0].i64(0).expect("n"), 8);
        }
        db.execute("DROP INDEX t_v", tenant_params![])
            .await
            .expect("drop index");
        for _ in 0..4 {
            let rows = db
                .query("SELECT count(*) FROM t WHERE v = ?1", tenant_params!["b"])
                .await
                .expect("count");
            assert_eq!(rows[0].i64(0).expect("n"), 8);
        }
        // Drop and recreate a table under a hot statement: it must see the new
        // table, and fail cleanly while the table is absent.
        let ins = "INSERT INTO u (id, name) VALUES (?1, ?2)";
        for i in 0..3_i64 {
            db.execute(ins, tenant_params![i, format!("n{i}")])
                .await
                .expect("ins u");
        }
        db.execute("DROP TABLE u", tenant_params![])
            .await
            .expect("drop");
        let err = db
            .execute(ins, tenant_params![9_i64, "n"])
            .await
            .expect_err("gone");
        assert!(matches!(err, TenantDbError::Sql(_)), "{err:?}");
        db.execute(
            "CREATE TABLE u (id INTEGER PRIMARY KEY, name TEXT, other TEXT)",
            tenant_params![],
        )
        .await
        .expect("recreate");
        db.execute(ins, tenant_params![1_i64, "fresh"])
            .await
            .expect("ins after recreate");
        db.execute(ins, tenant_params![2_i64, "fresh2"])
            .await
            .expect("ins after recreate");
        let rows = db
            .query("SELECT count(*) FROM u", tenant_params![])
            .await
            .expect("count");
        assert_eq!(rows[0].i64(0).expect("n"), 2);
    }
);

#[tokio::test]
async fn many_distinct_statements_stay_correct_beyond_the_cache_bound() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, 2).await;
    for i in 0..10_i64 {
        db.execute("INSERT INTO t (id, v) VALUES (?1, 'x')", tenant_params![i])
            .await
            .expect("insert");
    }
    // Dynamic IN lists of varying length, each repeated, well past the bound.
    for len in 1..=600_usize {
        let list = (0..len)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT count(*) FROM t WHERE id IN ({list})");
        for _ in 0..2 {
            let rows = db.query(sql.clone(), tenant_params![]).await.expect("in");
            assert_eq!(rows[0].i64(0).expect("n"), len.min(10) as i64);
        }
    }
    // Hot statements keep working after the dynamic churn.
    for i in 0..5_i64 {
        assert_eq!(text_of(&db, i).await.as_deref(), Some("x"));
    }
}

#[tokio::test]
async fn migration_on_the_writer_connection_is_seen_by_hot_statements() {
    use waddle_tenancy::tenant_db::build_template;
    use waddle_tenancy::tenant_schema::TenantMigration;
    const STEPS: &[TenantMigration] = &[TenantMigration {
        from: 1,
        to: 2,
        sql: "ALTER TABLE kv ADD COLUMN extra TEXT NOT NULL DEFAULT 'm'",
    }];
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("m.db");
    build_template(
        &path,
        "CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER NOT NULL);",
        1,
    )
    .await
    .expect("template");
    let v1 = TenantDbOptions::default()
        .with_expected_schema_version(1)
        .with_migrations(STEPS);
    let db = TenantDb::open(&path, v1).await.expect("open v1");
    for i in 0..4_i64 {
        db.execute(
            "INSERT INTO kv (k, v) VALUES (?1, 1)",
            tenant_params![format!("k{i}")],
        )
        .await
        .expect("insert");
        let rows = db
            .query(
                "SELECT * FROM kv WHERE k = ?1",
                tenant_params![format!("k{i}")],
            )
            .await
            .expect("select");
        assert_eq!(rows[0].len(), 2);
    }
    db.close().await.expect("close");
    // A new owner migrates 1 -> 2 on its own connection; its statements are
    // cached only after the migration.
    let v2 = TenantDbOptions::default()
        .with_expected_schema_version(2)
        .with_migrations(STEPS);
    let db = TenantDb::open(&path, v2).await.expect("open v2");
    for i in 0..4_i64 {
        let rows = db
            .query(
                "SELECT * FROM kv WHERE k = ?1",
                tenant_params![format!("k{i}")],
            )
            .await
            .expect("select");
        assert_eq!(rows[0].len(), 3);
        assert_eq!(rows[0].text(2).expect("extra"), "m");
    }
}
