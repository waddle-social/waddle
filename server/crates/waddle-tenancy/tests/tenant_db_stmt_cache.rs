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

// ---------------------------------------------------------------------------
// Cache effectiveness and the schema-change signal.

/// A hot write-and-read round, the shape of a message on the ingress path.
async fn hot_round(db: &TenantDb, i: i64) {
    db.execute(
        "INSERT OR REPLACE INTO t (id, v) VALUES (?1, 'h')",
        tenant_params![i],
    )
    .await
    .expect("hot insert");
    let rows = db
        .query("SELECT v, n FROM t WHERE id = ?1", tenant_params![i])
        .await
        .expect("hot select");
    assert_eq!(rows.len(), 1);
}

/// Cached share of the prepares made between two snapshots, writer role.
fn writer_hit_ratio(
    before: &waddle_tenancy::tenant_db::StmtCacheStats,
    after: &waddle_tenancy::tenant_db::StmtCacheStats,
) -> f64 {
    let hits = after.writer.hits - before.writer.hits;
    let all = after.writer.prepares() - before.writer.prepares();
    assert!(all > 0, "no prepares measured");
    hits as f64 / all as f64
}

#[tokio::test]
async fn savepoints_do_not_move_the_epoch_and_stay_cached() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, 0).await;
    let run = |db: TenantDb, rounds: i64| async move {
        for i in 0..rounds {
            db.transaction(move |tx| {
                tx.execute("SAVEPOINT waddle_source_alias_candidate", tenant_params![])?;
                tx.execute(
                    "INSERT OR REPLACE INTO t (id, v) VALUES (?1, 'sp')",
                    tenant_params![i],
                )?;
                if i % 2 == 0 {
                    tx.execute(
                        "ROLLBACK TO SAVEPOINT waddle_source_alias_candidate",
                        tenant_params![],
                    )?;
                }
                tx.execute(
                    "RELEASE SAVEPOINT waddle_source_alias_candidate",
                    tenant_params![],
                )?;
                Ok::<_, TenantDbError>(())
            })
            .await
            .expect("tx");
        }
    };
    run(db.clone(), 10).await;
    let before = db.stmt_cache_stats();
    run(db.clone(), 200).await;
    let after = db.stmt_cache_stats();
    assert_eq!(
        after.schema_epoch_changes, before.schema_epoch_changes,
        "savepoint control moved the schema epoch"
    );
    assert_eq!(after.writer.clears, before.writer.clears);
    let ratio = writer_hit_ratio(&before, &after);
    assert!(ratio > 0.95, "savepoints are cached, ratio {ratio}");
    // Only the rolled-back-to half was undone.
    let rows = db
        .query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("count");
    assert_eq!(rows[0].i64(0).expect("n"), 100);
}

both_topologies!(
    idempotent_ddl_does_not_disable_or_flush_the_cache,
    |db: TenantDb, readers: usize| async move {
        for i in 0..20 {
            hot_round(&db, i).await;
        }
        let before = db.stmt_cache_stats();
        for i in 0..1000_i64 {
            db.execute(
                "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT, n INTEGER NOT NULL DEFAULT 0)",
                tenant_params![],
            )
            .await
            .expect("no-op create table");
            db.execute(
                "CREATE INDEX IF NOT EXISTS t_n_idx ON t (n)",
                tenant_params![],
            )
            .await
            .expect("create index");
            hot_round(&db, i % 50).await;
            if i % 100 == 0 {
                // Batches and in-transaction no-ops too.
                db.transaction(|tx| {
                    tx.execute_batch(
                        "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT, n INTEGER NOT NULL DEFAULT 0); \
                         CREATE INDEX IF NOT EXISTS t_n_idx ON t (n);",
                    )?;
                    tx.execute("CREATE INDEX IF NOT EXISTS t_n_idx ON t (n)", tenant_params![])?;
                    Ok::<_, TenantDbError>(())
                })
                .await
                .expect("no-op tx");
            }
        }
        let after = db.stmt_cache_stats();
        // The first index creation is one real change; no-ops add nothing.
        assert!(
            after.schema_epoch_changes - before.schema_epoch_changes <= 1,
            "readers={readers}: {} epoch moves for 1000 no-op rounds",
            after.schema_epoch_changes - before.schema_epoch_changes
        );
        assert_eq!(after.writer.evictions, 0);
        // Measure the steady state after the single real change settled.
        let steady = db.stmt_cache_stats();
        for i in 0..200_i64 {
            db.execute(
                "CREATE INDEX IF NOT EXISTS t_n_idx ON t (n)",
                tenant_params![],
            )
            .await
            .expect("create index");
            hot_round(&db, i).await;
        }
        let end = db.stmt_cache_stats();
        assert_eq!(end.schema_epoch_changes, steady.schema_epoch_changes);
        assert_eq!(end.writer.clears, steady.writer.clears);
        let hits = end.writer.hits - steady.writer.hits + end.reader.hits - steady.reader.hits;
        let eligible = hits
            + (end.writer.fills - steady.writer.fills)
            + (end.reader.fills - steady.reader.fills);
        assert_eq!(eligible, hits, "every eligible prepare hit");
    }
);

#[tokio::test]
async fn fifty_real_schema_changes_keep_caching_and_stay_correct() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, 2).await;
    let start = db.stmt_cache_stats();
    for i in 0..50_i64 {
        db.execute(
            &format!("ALTER TABLE t ADD COLUMN c{i} INTEGER DEFAULT {i}"),
            tenant_params![],
        )
        .await
        .expect("alter");
        for round in 0..6_i64 {
            let id = i * 10 + round;
            db.execute("INSERT INTO t (id, v) VALUES (?1, 'x')", tenant_params![id])
                .await
                .expect("insert");
            let rows = db
                .query("SELECT * FROM t WHERE id = ?1", tenant_params![id])
                .await
                .expect("select *");
            assert_eq!(
                rows[0].len(),
                3 + (i as usize) + 1,
                "change {i} round {round}"
            );
            assert_eq!(rows[0].i64(3 + i as usize).expect("new col"), i);
        }
    }
    let mid = db.stmt_cache_stats();
    assert_eq!(mid.schema_epoch_changes - start.schema_epoch_changes, 50);
    // After 50 changes the cache still hits.
    for i in 0..100_i64 {
        hot_round(&db, 10_000 + i).await;
    }
    let end = db.stmt_cache_stats();
    let hits = (end.writer.hits - mid.writer.hits) + (end.reader.hits - mid.reader.hits);
    assert!(
        hits >= 190,
        "caching survived 50 schema changes, hits {hits}"
    );
    assert_eq!(end.schema_epoch_changes, mid.schema_epoch_changes);
    assert_eq!(end.writer.evictions, 0);
}

both_topologies!(
    ddl_inside_transactions_invalidates_on_commit_and_rollback,
    |db: TenantDb, readers: usize| async move {
        db.execute("INSERT INTO t (id, v) VALUES (1, 'a')", tenant_params![])
            .await
            .expect("seed");
        let select_all = "SELECT * FROM t WHERE id = ?1";
        let width = |rows: &[waddle_tenancy::tenant_db::Row]| rows[0].len();
        for _ in 0..4 {
            assert_eq!(
                width(
                    &db.query(select_all, tenant_params![1_i64])
                        .await
                        .expect("sel")
                ),
                3
            );
        }
        // Rolled back: the change is visible inside, gone after.
        let before = db.stmt_cache_stats();
        let mut tx = db.begin(TxMode::Write).await.expect("begin");
        tx.execute(
            "ALTER TABLE t ADD COLUMN x TEXT DEFAULT 'x'",
            tenant_params![],
        )
        .await
        .expect("alter");
        for _ in 0..3 {
            let rows = tx
                .query(select_all, tenant_params![1_i64])
                .await
                .expect("in tx");
            assert_eq!(width(&rows), 4, "writer sees its own uncommitted DDL");
        }
        tx.rollback().await.expect("rollback");
        for _ in 0..4 {
            assert_eq!(
                width(
                    &db.query(select_all, tenant_params![1_i64])
                        .await
                        .expect("sel")
                ),
                3,
                "readers={readers}: rolled-back DDL still visible"
            );
        }
        assert!(db.stmt_cache_stats().schema_epoch_changes >= before.schema_epoch_changes + 2);
        // Committed in a transaction: other connections see it after commit.
        let mut tx = db.begin(TxMode::Write).await.expect("begin");
        tx.execute(
            "ALTER TABLE t ADD COLUMN y TEXT DEFAULT 'y'",
            tenant_params![],
        )
        .await
        .expect("alter");
        tx.execute("CREATE INDEX t_y ON t (y)", tenant_params![])
            .await
            .expect("index");
        tx.commit().await.expect("commit");
        for _ in 0..4 {
            let rows = db
                .query(select_all, tenant_params![1_i64])
                .await
                .expect("sel");
            assert_eq!(width(&rows), 4, "readers={readers}: stale after commit");
            assert_eq!(rows[0].text(3).expect("y"), "y");
        }
        // DDL undone by ROLLBACK TO SAVEPOINT inside a transaction.
        let mut tx = db.begin(TxMode::Write).await.expect("begin");
        tx.execute("SAVEPOINT s", tenant_params![])
            .await
            .expect("sp");
        tx.execute(
            "ALTER TABLE t ADD COLUMN z TEXT DEFAULT 'z'",
            tenant_params![],
        )
        .await
        .expect("alter");
        assert_eq!(
            width(
                &tx.query(select_all, tenant_params![1_i64])
                    .await
                    .expect("in")
            ),
            5
        );
        tx.execute("ROLLBACK TO SAVEPOINT s", tenant_params![])
            .await
            .expect("rollback to");
        tx.execute("RELEASE SAVEPOINT s", tenant_params![])
            .await
            .expect("release");
        tx.commit().await.expect("commit");
        for _ in 0..4 {
            assert_eq!(
                width(
                    &db.query(select_all, tenant_params![1_i64])
                        .await
                        .expect("sel")
                ),
                4,
                "readers={readers}: savepoint-rolled-back column visible"
            );
        }
    }
);

#[tokio::test]
async fn dropping_a_cached_entry_for_churn_is_counted() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, 0).await;
    for len in 1..=700_usize {
        let list = (0..len)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT count(*) FROM t WHERE id IN ({list})");
        for _ in 0..2 {
            db.query(sql.clone(), tenant_params![]).await.expect("in");
        }
    }
    let stats = db.stmt_cache_stats();
    assert!(
        stats.writer.evictions > 0,
        "bounded cache evicted: {stats:?}"
    );
    assert!(stats.writer.first_use >= 700);
    // The hot statement still hits after the churn.
    let before = db.stmt_cache_stats();
    for i in 0..50 {
        hot_round(&db, i).await;
    }
    let after = db.stmt_cache_stats();
    assert!(writer_hit_ratio(&before, &after) > 0.9);
}
