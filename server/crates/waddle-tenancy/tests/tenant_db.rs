//! Tests for the per-tenant database owner thread (ADR-0022 PR 2 core).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::time::{interval, sleep, timeout, MissedTickBehavior};
use waddle_tenancy::tenant_db::{
    build_template, provision_from_template, reentrancy_scope, OpenLimit, TenantDb, TenantDbError,
    TenantDbOptions, TxMode, Value,
};
use waddle_tenancy::tenant_params;
use waddle_tenancy::tenant_schema::TenantMigration;

/// Intentionally blocks the calling thread for `duration`. Used inside
/// `db.transaction(..)` closures, which run on the tenant DB's dedicated owner
/// thread, to hold that thread busy and exercise timeout/cancellation paths.
/// The sender is kept alive so the wait lasts the full duration rather than
/// returning early on disconnect.
fn block_owner_thread(duration: Duration) {
    let (_keep_open, rx) = std::sync::mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

const SCHEMA: &str = "\
CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER NOT NULL);\
CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, who TEXT NOT NULL, n INTEGER NOT NULL);\
CREATE TABLE guarded (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);";

async fn open_plain(dir: &TempDir, name: &str) -> TenantDb {
    let db = TenantDb::open(dir.path().join(name), TenantDbOptions::default())
        .await
        .expect("open");
    db.execute(
        "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    db
}

async fn count(db: &TenantDb, table: &str) -> i64 {
    let rows = db
        .query(format!("SELECT count(*) FROM {table}"), tenant_params![])
        .await
        .expect("count");
    rows[0].i64(0).expect("int")
}

/// Wait until every owner thread released its open-limit slot.
async fn wait_released(limit: &OpenLimit) {
    for _ in 0..500 {
        if limit.open() == 0 {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("owner thread did not exit");
}

#[tokio::test]
async fn execute_and_query_round_trip_typed_values() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute(
        "CREATE TABLE ty (i INTEGER, r REAL, s TEXT, b BLOB, n TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    let changed = db
        .execute(
            "INSERT INTO ty VALUES (?1, ?2, ?3, ?4, ?5)",
            tenant_params![7_i64, 1.5_f64, "héllo", vec![1_u8, 2, 3], None::<i64>],
        )
        .await
        .expect("insert");
    assert_eq!(changed, 1);
    let rows = db
        .query("SELECT i, r, s, b, n FROM ty", tenant_params![])
        .await
        .expect("query");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.columns(), ["i", "r", "s", "b", "n"]);
    assert_eq!(row.i64(0).expect("i"), 7);
    assert!((row.f64(1).expect("r") - 1.5).abs() < f64::EPSILON);
    assert_eq!(row.text(2).expect("s"), "héllo");
    assert_eq!(row.blob(3).expect("b"), [1, 2, 3]);
    assert_eq!(row.value(4), Some(&Value::Null));
    assert_eq!(row.opt_text(4).expect("n"), None);
    assert!(row.i64(2).is_err());
    assert!(row.i64(99).is_err());
    db.close().await.expect("close");
}

#[tokio::test]
async fn execute_rejects_row_returning_and_query_handles_returning() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    assert!(db.execute("SELECT 1", tenant_params![]).await.is_err());
    // The failed statement must not wedge the connection.
    let rows = db
        .query(
            "INSERT INTO t (v) VALUES ('x') RETURNING id",
            tenant_params![],
        )
        .await
        .expect("returning");
    assert_eq!(rows[0].i64(0).expect("id"), 1);
    assert_eq!(count(&db, "t").await, 1);
}

#[tokio::test]
async fn constraint_errors_are_classified() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute("CREATE TABLE u (name TEXT PRIMARY KEY)", tenant_params![])
        .await
        .expect("create");
    db.execute("INSERT INTO u VALUES ('a')", tenant_params![])
        .await
        .expect("first");
    let err = db
        .execute("INSERT INTO u VALUES ('a')", tenant_params![])
        .await
        .expect_err("duplicate");
    assert!(matches!(err, TenantDbError::Constraint(_)), "{err:?}");
    assert!(!err.is_retryable());
    assert!(TenantDbError::Busy(String::new()).is_retryable());
    assert!(TenantDbError::Conflict(String::new()).is_retryable());
}

#[tokio::test]
async fn an_upsert_whose_conflict_target_has_no_key_fails_without_retry() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute(
        "CREATE TABLE o (plugin_id TEXT PRIMARY KEY)",
        tenant_params![],
    )
    .await
    .expect("create");
    let err = db
        .execute(
            "INSERT INTO o (plugin_id) VALUES ('p') ON CONFLICT (muc_domain, plugin_id) DO NOTHING",
            tenant_params![],
        )
        .await
        .expect_err("no key matches the conflict target");
    assert!(!err.is_retryable(), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_through_many_handles_serialize_cleanly() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute(
        "CREATE TABLE ctr (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)",
        tenant_params![],
    )
    .await
    .expect("create");
    db.execute("INSERT INTO ctr VALUES (1, 0)", tenant_params![])
        .await
        .expect("seed");

    const WRITERS: usize = 16;
    const PER_WRITER: usize = 25;
    let mut tasks = Vec::new();
    for w in 0..WRITERS {
        let handle = db.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..PER_WRITER {
                handle
                    .transaction(move |tx| {
                        // Read-modify-write: lost updates would show as a short counter.
                        let rows = tx.query("SELECT n FROM ctr WHERE id = 1", tenant_params![])?;
                        let n = rows[0].i64(0)?;
                        tx.execute("UPDATE ctr SET n = ?1 WHERE id = 1", tenant_params![n + 1])?;
                        tx.execute(
                            "INSERT INTO t (v) VALUES (?1)",
                            tenant_params![format!("{w}-{i}")],
                        )?;
                        Ok::<_, TenantDbError>(())
                    })
                    .await
                    .expect("tx");
            }
        }));
    }
    for t in tasks {
        t.await.expect("join");
    }
    let total = i64::try_from(WRITERS * PER_WRITER).expect("fits");
    let rows = db
        .query("SELECT n FROM ctr WHERE id = 1", tenant_params![])
        .await
        .expect("read");
    assert_eq!(rows[0].i64(0).expect("n"), total);
    assert_eq!(count(&db, "t").await, total);
}

#[tokio::test]
async fn two_owners_on_one_file_retry_begin_and_commit() {
    // Two owner threads on one file contend for the write lock; BEGIN/COMMIT
    // retry with jitter must keep every transaction succeeding or fail with a
    // typed retryable error, never corrupt data or deadlock.
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("shared.db");
    let a = TenantDb::open(&path, TenantDbOptions::default())
        .await
        .expect("a");
    a.execute(
        "CREATE TABLE s (id INTEGER PRIMARY KEY, who TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    let b = TenantDb::open(&path, TenantDbOptions::default())
        .await
        .expect("b");
    let mut tasks = Vec::new();
    for (who, db) in [("a", a.clone()), ("b", b.clone())] {
        tasks.push(tokio::spawn(async move {
            let mut ok = 0_i64;
            for _ in 0..30 {
                let res = db
                    .transaction(move |tx| {
                        tx.execute("INSERT INTO s (who) VALUES (?1)", tenant_params![who])?;
                        Ok::<_, TenantDbError>(())
                    })
                    .await;
                match res {
                    Ok(()) => ok += 1,
                    Err(e) => assert!(e.is_retryable(), "unexpected {e:?}"),
                }
            }
            ok
        }));
    }
    let mut committed = 0;
    for t in tasks {
        committed += t.await.expect("join");
    }
    assert!(committed > 0);
    assert_eq!(count(&a, "s").await, committed);
}

#[tokio::test]
async fn transaction_error_rolls_back_and_next_transaction_is_clean() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    let res: Result<(), TenantDbError> = db
        .transaction(|tx| {
            tx.execute("INSERT INTO t (v) VALUES ('one')", tenant_params![])?;
            tx.execute("INSERT INTO t (v) VALUES ('two')", tenant_params![])?;
            // SQL error mid-transaction.
            tx.execute("INSERT INTO missing_table VALUES (1)", tenant_params![])?;
            Ok(())
        })
        .await;
    assert!(res.is_err());
    assert_eq!(count(&db, "t").await, 0);

    // A caller-defined error type with a domain failure also rolls back.
    #[derive(Debug)]
    enum AppError {
        Db(TenantDbError),
        Domain,
    }
    impl From<TenantDbError> for AppError {
        fn from(e: TenantDbError) -> Self {
            Self::Db(e)
        }
    }
    let res: Result<(), AppError> = db
        .transaction(|tx| {
            tx.execute("INSERT INTO t (v) VALUES ('three')", tenant_params![])?;
            Err(AppError::Domain)
        })
        .await;
    assert!(matches!(res, Err(AppError::Domain)));
    let res: Result<(), AppError> = db
        .transaction(|tx| {
            tx.execute("INSERT INTO nope VALUES (1)", tenant_params![])?;
            Ok(())
        })
        .await;
    assert!(
        matches!(res, Err(AppError::Db(TenantDbError::Sql(_)))),
        "{res:?}"
    );
    assert_eq!(count(&db, "t").await, 0);

    db.transaction(|tx| {
        tx.execute("INSERT INTO t (v) VALUES ('ok')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("clean tx after rollbacks");
    assert_eq!(count(&db, "t").await, 1);
}

#[tokio::test]
async fn panic_in_closure_rolls_back_and_actor_survives() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    let res: Result<(), TenantDbError> = db
        .transaction(|tx| {
            tx.execute("INSERT INTO t (v) VALUES ('doomed')", tenant_params![])?;
            panic!("boom");
        })
        .await;
    match res {
        Err(TenantDbError::Panicked(msg)) => assert!(msg.contains("boom"), "{msg}"),
        other => panic!("expected Panicked, got {other:?}"),
    }
    assert_eq!(count(&db, "t").await, 0);
    db.transaction(|tx| {
        tx.execute("INSERT INTO t (v) VALUES ('after')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("actor still serves");
    assert_eq!(count(&db, "t").await, 1);
}

#[tokio::test]
async fn stray_begin_via_execute_is_rolled_back_before_next_request() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute("BEGIN", tenant_params![]).await.expect("begin");
    // The stray BEGIN was rolled back as soon as its request finished, so
    // this write is its own autocommit statement, not part of a leaked tx.
    db.execute("INSERT INTO t (v) VALUES ('standalone')", tenant_params![])
        .await
        .expect("insert");
    db.execute("ROLLBACK", tenant_params![])
        .await
        .expect_err("no transaction is active any more");
    assert_eq!(count(&db, "t").await, 1);
    db.transaction(|tx| {
        tx.execute("INSERT INTO t (v) VALUES ('fine')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("BEGIN IMMEDIATE works afterwards");
    assert_eq!(count(&db, "t").await, 2);
}

#[tokio::test]
async fn closure_that_commits_itself_is_reported() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    let res: Result<(), TenantDbError> = db
        .transaction(|tx| {
            tx.execute("INSERT INTO t (v) VALUES ('x')", tenant_params![])?;
            tx.execute("COMMIT", tenant_params![])?;
            Ok(())
        })
        .await;
    assert!(
        matches!(res, Err(TenantDbError::TransactionEnded)),
        "{res:?}"
    );
    db.transaction(|tx| {
        tx.execute("INSERT INTO t (v) VALUES ('y')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("next tx fine");
}

#[tokio::test]
async fn dropping_a_running_transaction_future_never_leaves_a_transaction_open() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    let started = Arc::new(AtomicBool::new(false));
    let started_in = Arc::clone(&started);
    // The closure is mid-flight (slow, between its two inserts) when the
    // caller times out and drops the future.
    let slow = db.transaction(move |tx| {
        started_in.store(true, Ordering::SeqCst);
        tx.execute("INSERT INTO t (v) VALUES ('first')", tenant_params![])?;
        block_owner_thread(Duration::from_millis(300));
        tx.execute("INSERT INTO t (v) VALUES ('second')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    });
    let res = timeout(Duration::from_millis(50), slow).await;
    assert!(res.is_err(), "caller timed out");
    assert!(started.load(Ordering::SeqCst), "closure had started");

    // The next transaction queues behind the running one and sees a clean,
    // fully committed state: both rows or neither, never a half transaction.
    // (Autocommit reads go to read connections and are not ordered behind it.)
    settled_count(&db, "t").await;
    let rows = db
        .query("SELECT v FROM t ORDER BY id", tenant_params![])
        .await
        .expect("query after cancel");
    let vals: Vec<&str> = rows.iter().map(|r| r.text(0).expect("v")).collect();
    assert_eq!(vals, ["first", "second"]);

    // And the connection is in autocommit: a new transaction begins fine and
    // the cancelled one's writes are not mixed into it.
    db.transaction(|tx| {
        tx.execute("INSERT INTO t (v) VALUES ('next-user')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("next user");
    assert_eq!(count(&db, "t").await, 3);
}

#[tokio::test]
async fn dropping_a_queued_request_before_it_starts_skips_it() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    // Occupy the owner thread.
    let blocker = {
        let db = db.clone();
        tokio::spawn(async move {
            db.transaction(|tx| {
                tx.execute("INSERT INTO t (v) VALUES ('blocker')", tenant_params![])?;
                block_owner_thread(Duration::from_millis(300));
                Ok::<_, TenantDbError>(())
            })
            .await
        })
    };
    sleep(Duration::from_millis(50)).await;

    // Queue several requests behind it and cancel them before the thread
    // gets to them.
    let queued_tx = timeout(
        Duration::from_millis(20),
        db.transaction(|tx| {
            tx.execute("INSERT INTO t (v) VALUES ('skipped-tx')", tenant_params![])?;
            Ok::<_, TenantDbError>(())
        }),
    )
    .await;
    assert!(queued_tx.is_err());
    let queued_exec = timeout(
        Duration::from_millis(20),
        db.execute(
            "INSERT INTO t (v) VALUES ('skipped-exec')",
            tenant_params![],
        ),
    )
    .await;
    assert!(queued_exec.is_err());

    blocker.await.expect("join").expect("blocker committed");
    let rows = db
        .query("SELECT v FROM t ORDER BY id", tenant_params![])
        .await
        .expect("query");
    let vals: Vec<&str> = rows.iter().map(|r| r.text(0).expect("v")).collect();
    assert_eq!(
        vals,
        ["blocker"],
        "cancelled-before-start requests never ran"
    );
}

#[tokio::test]
async fn close_checkpoints_and_data_survives_reopen() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("dur.db");
    let limit = OpenLimit::new(4);
    let opts = TenantDbOptions::default().with_open_limit(limit.clone());
    let db = TenantDb::open(&path, opts.clone()).await.expect("open");
    db.execute(
        "CREATE TABLE d (id INTEGER PRIMARY KEY, v TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    for i in 0..50 {
        db.execute(
            "INSERT INTO d (v) VALUES (?1)",
            tenant_params![format!("v{i}")],
        )
        .await
        .expect("insert");
    }
    let other = db.clone();
    db.close().await.expect("close joins");
    assert_eq!(limit.open(), 0, "close joined the owner thread");
    assert!(
        matches!(
            other
                .execute("INSERT INTO d (v) VALUES ('late')", tenant_params![])
                .await,
            Err(TenantDbError::Closed)
        ),
        "clones of a closed handle fail with Closed"
    );
    let wal = dir.path().join("dur.db-wal");
    assert!(
        std::fs::metadata(&wal).map_or(true, |m| m.len() == 0),
        "wal truncated by close"
    );

    let db = TenantDb::open(&path, opts).await.expect("reopen");
    assert_eq!(count(&db, "d").await, 50);
    db.close().await.expect("close");
}

#[tokio::test]
async fn dropping_the_last_handle_shuts_the_thread_down_durably() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("drop.db");
    let limit = OpenLimit::new(4);
    let opts = TenantDbOptions::default().with_open_limit(limit.clone());
    let db = TenantDb::open(&path, opts.clone()).await.expect("open");
    db.execute(
        "CREATE TABLE d (id INTEGER PRIMARY KEY, v TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    db.execute("INSERT INTO d (v) VALUES ('kept')", tenant_params![])
        .await
        .expect("insert");
    let clone = db.clone();
    drop(db);
    assert_eq!(limit.open(), 1, "a clone keeps the thread alive");
    assert_eq!(count(&clone, "d").await, 1);
    drop(clone);
    wait_released(&limit).await;

    let db = TenantDb::open(&path, opts).await.expect("reopen");
    assert_eq!(count(&db, "d").await, 1);
}

#[tokio::test]
async fn max_open_limit_is_enforced_and_released() {
    let dir = TempDir::new().expect("tmp");
    let opts = TenantDbOptions::default().with_max_open(2);
    let a = TenantDb::open(dir.path().join("a.db"), opts.clone())
        .await
        .expect("a");
    let b = TenantDb::open(dir.path().join("b.db"), opts.clone())
        .await
        .expect("b");
    let err = TenantDb::open(dir.path().join("c.db"), opts.clone())
        .await
        .expect_err("third");
    assert!(
        matches!(err, TenantDbError::TooManyOpen { max: 2 }),
        "{err:?}"
    );
    a.close().await.expect("close a");
    let c = TenantDb::open(dir.path().join("c.db"), opts.clone())
        .await
        .expect("slot freed");
    assert_eq!(opts.open_limit().open(), 2);
    b.close().await.expect("close b");
    c.close().await.expect("close c");
    assert_eq!(opts.open_limit().open(), 0);
}

#[tokio::test]
async fn failed_open_releases_its_slot() {
    let dir = TempDir::new().expect("tmp");
    let opts = TenantDbOptions::default().with_max_open(1);
    // Directory path: cannot be opened as a database.
    assert!(TenantDb::open(dir.path(), opts.clone()).await.is_err());
    assert_eq!(opts.open_limit().open(), 0);
    let ok = TenantDb::open(dir.path().join("a.db"), opts).await;
    assert!(ok.is_ok());
}

#[tokio::test]
async fn cache_size_option_is_applied() {
    let dir = TempDir::new().expect("tmp");
    let db = TenantDb::open(
        dir.path().join("a.db"),
        TenantDbOptions::default().with_cache_size_kib(4096),
    )
    .await
    .expect("open");
    let rows = db
        .query("PRAGMA cache_size", tenant_params![])
        .await
        .expect("pragma");
    // Negative values are KiB (turso floors the effective cache at 200 pages).
    assert_eq!(rows[0].i64(0).expect("n"), -4096);
}

#[tokio::test]
async fn template_clones_are_isolated_and_versioned() {
    let dir = TempDir::new().expect("tmp");
    let template = dir.path().join("template.db");
    build_template(&template, SCHEMA, 3)
        .await
        .expect("template");
    // The template is a single complete file.
    assert!(!dir.path().join("template.db.building").exists());
    assert!(std::fs::metadata(dir.path().join("template.db-wal")).map_or(true, |m| m.len() == 0));
    assert!(
        build_template(&template, SCHEMA, 3).await.is_err(),
        "no clobber"
    );

    let a_path = dir.path().join("tenants").join("a.db");
    let b_path = dir.path().join("tenants").join("b.db");
    provision_from_template(&template, &a_path)
        .await
        .expect("a");
    provision_from_template(&template, &b_path)
        .await
        .expect("b");
    let again = provision_from_template(&template, &a_path)
        .await
        .expect_err("dest exists");
    assert!(
        matches!(&again, TenantDbError::Io { source, .. } if source.kind() == std::io::ErrorKind::AlreadyExists),
        "{again:?}"
    );

    let opts = TenantDbOptions::default().with_expected_schema_version(3);
    let a = TenantDb::open(&a_path, opts.clone()).await.expect("open a");
    let b = TenantDb::open(&b_path, opts).await.expect("open b");
    a.ensure_schema_version(3).await.expect("a version");
    assert!(matches!(
        b.ensure_schema_version(4).await,
        Err(TenantDbError::SchemaVersion {
            expected: 4,
            found: Some(3),
            ..
        })
    ));

    a.execute("INSERT INTO kv VALUES ('only', 1)", tenant_params![])
        .await
        .expect("write a");
    assert_eq!(count(&a, "kv").await, 1);
    assert_eq!(
        count(&b, "kv").await,
        0,
        "writes to a clone do not reach siblings"
    );
    a.close().await.expect("close a");
    b.close().await.expect("close b");

    // The template itself was never modified by tenants.
    let t = TenantDb::open(&template, TenantDbOptions::default())
        .await
        .expect("open template");
    assert_eq!(count(&t, "kv").await, 0);
    t.close().await.expect("close");
}

/// A schema version no migration leads to.
const UNREACHABLE_VERSION: i64 = i64::MAX;

#[tokio::test]
async fn schema_version_mismatch_and_missing_fail_open() {
    let dir = TempDir::new().expect("tmp");
    let template = dir.path().join("template.db");
    build_template(&template, SCHEMA, 2)
        .await
        .expect("template");
    let wrong = TenantDb::open(
        &template,
        TenantDbOptions::default().with_expected_schema_version(UNREACHABLE_VERSION),
    )
    .await;
    assert!(
        matches!(
            wrong,
            Err(TenantDbError::SchemaVersion {
                expected: UNREACHABLE_VERSION,
                found: Some(2),
                ..
            })
        ),
        "{wrong:?}"
    );

    // A bare file has no schema_version table at all.
    let bare = TenantDb::open(
        dir.path().join("bare.db"),
        TenantDbOptions::default().with_expected_schema_version(1),
    )
    .await;
    assert!(
        matches!(
            bare,
            Err(TenantDbError::SchemaVersion {
                expected: 1,
                found: None,
                ..
            })
        ),
        "{bare:?}"
    );
}

/// A test chain: 2 -> 3 adds a column (fails if applied twice), 3 -> 4 adds a
/// table, and nothing leads from 5.
const STEPS: &[TenantMigration] = &[
    TenantMigration {
        from: 2,
        to: 3,
        sql: "ALTER TABLE kv ADD COLUMN extra TEXT;",
    },
    TenantMigration {
        from: 3,
        to: 4,
        sql: "CREATE TABLE added (id INTEGER PRIMARY KEY);",
    },
    TenantMigration {
        from: 5,
        to: 6,
        sql: "CREATE TABLE never (id INTEGER PRIMARY KEY);",
    },
];

async fn stored_version(db: &TenantDb) -> i64 {
    let rows = db
        .query("SELECT version FROM schema_version", tenant_params![])
        .await
        .expect("version");
    rows[0].i64(0).expect("int")
}

#[tokio::test]
async fn open_migrates_an_older_version_forward_once() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("old.db");
    build_template(&path, SCHEMA, 2).await.expect("template");
    let opts = TenantDbOptions::default()
        .with_expected_schema_version(4)
        .with_migrations(STEPS);

    let db = TenantDb::open(&path, opts.clone()).await.expect("migrate");
    assert_eq!(stored_version(&db).await, 4);
    db.execute(
        "INSERT INTO kv (k, v, extra) VALUES ('a', 1, 'x')",
        tenant_params![],
    )
    .await
    .expect("2 -> 3 applied");
    assert_eq!(count(&db, "added").await, 0, "3 -> 4 applied");
    db.close().await.expect("close");

    // Re-opening at the current version runs no step (2 -> 3 would fail on
    // the existing column).
    let again = TenantDb::open(&path, opts).await.expect("reopen");
    assert_eq!(stored_version(&again).await, 4);
    assert_eq!(count(&again, "kv").await, 1);
    again.close().await.expect("close");
}

#[tokio::test]
async fn concurrent_opens_migrate_exactly_once() {
    let dir = TempDir::new().expect("tmp");
    let path = dir.path().join("old.db");
    build_template(&path, SCHEMA, 2).await.expect("template");
    let opts = TenantDbOptions::default()
        .with_expected_schema_version(4)
        .with_migrations(STEPS);
    let (a, b) = tokio::join!(
        TenantDb::open(&path, opts.clone()),
        TenantDb::open(&path, opts.clone())
    );
    let a = a.expect("open a");
    let b = b.expect("open b");
    assert_eq!(stored_version(&a).await, 4);
    assert_eq!(stored_version(&b).await, 4);
    a.close().await.expect("close a");
    b.close().await.expect("close b");
}

#[tokio::test]
async fn open_refuses_gaps_and_newer_versions_without_writing() {
    let dir = TempDir::new().expect("tmp");
    let gap = dir.path().join("gap.db");
    build_template(&gap, SCHEMA, 4).await.expect("template");
    let refused = TenantDb::open(
        &gap,
        TenantDbOptions::default()
            .with_expected_schema_version(6)
            .with_migrations(STEPS),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(TenantDbError::SchemaVersion {
                expected: 6,
                found: Some(4),
                ..
            })
        ),
        "{refused:?}"
    );

    let newer = TenantDb::open(
        &gap,
        TenantDbOptions::default()
            .with_expected_schema_version(3)
            .with_migrations(STEPS),
    )
    .await;
    assert!(
        matches!(
            newer,
            Err(TenantDbError::SchemaVersion {
                expected: 3,
                found: Some(4),
                ..
            })
        ),
        "{newer:?}"
    );

    let db = TenantDb::open(&gap, TenantDbOptions::default())
        .await
        .expect("open unchecked");
    assert_eq!(stored_version(&db).await, 4);
    let never = db
        .query(
            "SELECT count(*) FROM sqlite_master WHERE name = 'never'",
            tenant_params![],
        )
        .await
        .expect("master");
    assert_eq!(never[0].i64(0).expect("int"), 0);
    db.close().await.expect("close");
}

#[tokio::test]
async fn failed_template_build_leaves_nothing_behind() {
    let dir = TempDir::new().expect("tmp");
    let template = dir.path().join("bad.db");
    assert!(
        build_template(&template, "CREATE TABLE ok (a);\nNOT SQL;", 1)
            .await
            .is_err()
    );
    assert!(!template.exists());
    assert!(!dir.path().join("bad.db.building").exists());
}

#[tokio::test]
async fn provision_requires_a_checkpointed_template() {
    let dir = TempDir::new().expect("tmp");
    let missing =
        provision_from_template(dir.path().join("nope.db"), dir.path().join("x.db")).await;
    assert!(missing.is_err());
    assert!(!dir.path().join("x.db").exists());
}

#[tokio::test]
async fn foreign_keys_and_triggers_work_through_the_actor() {
    let dir = TempDir::new().expect("tmp");
    let template = dir.path().join("t.db");
    build_template(
        &template,
        "CREATE TABLE p (id INTEGER PRIMARY KEY);\
         CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER NOT NULL REFERENCES p(id) ON DELETE CASCADE);",
        1,
    )
    .await
    .expect("template");
    let path = dir.path().join("a.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision");
    let db = TenantDb::open(&path, TenantDbOptions::default())
        .await
        .expect("open");
    let bad = db
        .execute("INSERT INTO c (p) VALUES (99)", tenant_params![])
        .await;
    assert!(bad.is_err(), "FK enforced");
    db.execute("INSERT INTO p VALUES (1)", tenant_params![])
        .await
        .expect("p");
    db.execute("INSERT INTO c (p) VALUES (1)", tenant_params![])
        .await
        .expect("c");
    db.execute("DELETE FROM p WHERE id = 1", tenant_params![])
        .await
        .expect("cascade");
    assert_eq!(count(&db, "c").await, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn big_commit_does_not_stall_the_async_runtime() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "big.db").await;

    // A 1 ms ticker sharing the single runtime thread with the caller.
    let stop = Arc::new(AtomicBool::new(false));
    let stop_in = Arc::clone(&stop);
    let ticker = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = Instant::now();
        let mut worst = Duration::ZERO;
        let mut ticks = 0_u32;
        while !stop_in.load(Ordering::Acquire) {
            tick.tick().await;
            let now = Instant::now();
            worst = worst.max(now - last);
            last = now;
            ticks += 1;
        }
        (worst, ticks)
    });
    sleep(Duration::from_millis(20)).await;

    let started = Instant::now();
    db.transaction(|tx| {
        for i in 0..40_000_i64 {
            tx.execute(
                "INSERT INTO t (v) VALUES (?1)",
                tenant_params![format!("payload-{i:0>200}")],
            )?;
        }
        Ok::<_, TenantDbError>(())
    })
    .await
    .expect("big tx");
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Release);
    let (worst, ticks) = ticker.await.expect("ticker");

    assert_eq!(count(&db, "t").await, 40_000);
    assert!(ticks > 10, "ticker ran ({ticks} ticks over {elapsed:?})");
    assert!(
        worst < Duration::from_millis(100),
        "runtime stalled: worst tick gap {worst:?} during a {elapsed:?} commit"
    );
}

// ---------------------------------------------------------------------------
// Interactive transactions (PR T1)
// ---------------------------------------------------------------------------

async fn open_with(dir: &TempDir, name: &str, opts: TenantDbOptions) -> TenantDb {
    let db = TenantDb::open(dir.path().join(name), opts)
        .await
        .expect("open");
    db.execute(
        "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT)",
        tenant_params![],
    )
    .await
    .expect("create");
    db
}

/// Row count as seen by a fresh write transaction: queued behind any prior
/// transaction on the owner thread, so it observes the settled state.
async fn settled_count(db: &TenantDb, table: &str) -> i64 {
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    let rows = tx
        .query(format!("SELECT count(*) FROM {table}"), tenant_params![])
        .await
        .expect("count");
    tx.rollback().await.expect("rollback");
    rows[0].i64(0).expect("int")
}

#[tokio::test]
async fn interactive_commit_and_rollback_round_trip() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    assert_eq!(tx.mode(), TxMode::Write);
    assert_eq!(
        tx.execute("INSERT INTO t (v) VALUES ('a')", tenant_params![])
            .await
            .expect("insert"),
        1
    );
    let rows = tx
        .query(
            "INSERT INTO t (v) VALUES ('b') RETURNING id",
            tenant_params![],
        )
        .await
        .expect("returning");
    assert_eq!(rows[0].i64(0).expect("id"), 2);
    tx.execute_batch("INSERT INTO t (v) VALUES ('c'); INSERT INTO t (v) VALUES ('d')")
        .await
        .expect("batch");
    // Read-your-writes inside the transaction.
    let seen = tx
        .query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("count");
    assert_eq!(seen[0].i64(0).expect("n"), 4);
    tx.commit().await.expect("commit");
    assert_eq!(count(&db, "t").await, 4);

    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('gone')", tenant_params![])
        .await
        .expect("insert");
    tx.rollback().await.expect("rollback");
    assert_eq!(count(&db, "t").await, 4);

    // A failing statement leaves the transaction usable; the caller decides.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('kept')", tenant_params![])
        .await
        .expect("insert");
    let err = tx
        .execute("INSERT INTO nope VALUES (1)", tenant_params![])
        .await
        .expect_err("bad sql");
    assert!(matches!(err, TenantDbError::Sql(_)), "{err:?}");
    tx.commit().await.expect("commit");
    assert_eq!(count(&db, "t").await, 5);
}

#[tokio::test]
async fn dropping_the_handle_rolls_back() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    {
        let mut tx = db.begin(TxMode::Write).await.expect("begin");
        tx.execute("INSERT INTO t (v) VALUES ('x')", tenant_params![])
            .await
            .expect("insert");
    }
    assert_eq!(settled_count(&db, "t").await, 0);
}

#[tokio::test]
async fn cancelling_a_statement_mid_flight_rolls_the_transaction_back() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    let mut batch = String::new();
    for _ in 0..20_000 {
        batch.push_str("INSERT INTO t (v) VALUES ('slow');");
    }
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    let res = timeout(Duration::from_millis(5), tx.execute_batch(batch)).await;
    assert!(res.is_err(), "the batch outlives the caller's timeout");

    // The handle survived but its transaction state is unknown, so it refuses
    // further work and rolls back instead of committing a half result.
    let err = tx
        .execute("INSERT INTO t (v) VALUES ('after')", tenant_params![])
        .await
        .expect_err("tainted");
    assert!(
        matches!(err, TenantDbError::TransactionCancelled),
        "{err:?}"
    );
    let err = tx.commit().await.expect_err("commit of a dead tx");
    assert!(
        matches!(
            err,
            TenantDbError::TransactionEnded | TenantDbError::TransactionCancelled
        ),
        "{err:?}"
    );
    assert_eq!(settled_count(&db, "t").await, 0);
}

#[tokio::test]
async fn cancelling_before_and_after_commit_is_all_or_nothing() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;

    // Before the commit is sent: dropping the unpolled commit future (and so
    // the handle) rolls back.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('before')", tenant_params![])
        .await
        .expect("insert");
    drop(tx.commit());
    assert_eq!(settled_count(&db, "t").await, 0);

    // After the commit command is sent: it commits even though the caller's
    // future is dropped right away.
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('after')", tenant_params![])
        .await
        .expect("insert");
    tokio::select! {
        biased;
        _ = tx.commit() => {}
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(settled_count(&db, "t").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_contending_writers_never_interleave() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute(
        "CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, who INTEGER NOT NULL)",
        tenant_params![],
    )
    .await
    .expect("create log");

    const WRITERS: i64 = 16;
    const ROWS: usize = 6;
    let mut tasks = Vec::new();
    for who in 0..WRITERS {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let mut tx = db.begin(TxMode::Write).await?;
            for _ in 0..ROWS {
                tx.execute("INSERT INTO log (who) VALUES (?1)", tenant_params![who])
                    .await?;
                // Non-database await between statements; others must wait.
                sleep(Duration::from_millis(2)).await;
            }
            tx.commit().await
        }));
    }
    for task in tasks {
        task.await.expect("join").expect("writer");
    }
    let rows = db
        .query("SELECT who FROM log ORDER BY id", tenant_params![])
        .await
        .expect("log");
    let order: Vec<i64> = rows.iter().map(|r| r.i64(0).expect("who")).collect();
    assert_eq!(order.len(), WRITERS as usize * ROWS);
    for chunk in order.chunks(ROWS) {
        assert!(
            chunk.iter().all(|w| *w == chunk[0]),
            "interleaved statements: {order:?}"
        );
    }
    let mut who: Vec<i64> = order.chunks(ROWS).map(|c| c[0]).collect();
    who.sort_unstable();
    who.dedup();
    assert_eq!(who.len(), WRITERS as usize);
}

#[tokio::test]
async fn idle_transaction_times_out_and_rolls_back() {
    let dir = TempDir::new().expect("tmp");
    let db = open_with(
        &dir,
        "a.db",
        TenantDbOptions::default().with_tx_idle_timeout(Duration::from_millis(100)),
    )
    .await;

    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('abandoned')", tenant_params![])
        .await
        .expect("insert");
    sleep(Duration::from_millis(400)).await;
    let err = tx
        .execute("INSERT INTO t (v) VALUES ('late')", tenant_params![])
        .await
        .expect_err("timed out");
    assert!(matches!(err, TenantDbError::TransactionTimedOut), "{err:?}");
    let err = tx.commit().await.expect_err("commit after timeout");
    assert!(matches!(err, TenantDbError::TransactionTimedOut), "{err:?}");
    assert_eq!(db.tx_stats().idle_timeouts, 1);
    assert_eq!(settled_count(&db, "t").await, 0);
}

#[tokio::test]
async fn slow_gap_between_statements_is_counted() {
    let dir = TempDir::new().expect("tmp");
    let db = open_with(
        &dir,
        "a.db",
        TenantDbOptions::default().with_tx_gap_warn(Duration::from_millis(30)),
    )
    .await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('a')", tenant_params![])
        .await
        .expect("fast");
    assert_eq!(db.tx_stats().slow_gaps, 0);
    sleep(Duration::from_millis(100)).await;
    tx.execute("INSERT INTO t (v) VALUES ('b')", tenant_params![])
        .await
        .expect("after gap");
    tx.commit().await.expect("commit");
    assert_eq!(db.tx_stats().slow_gaps, 1);
    assert_eq!(db.tx_stats().idle_timeouts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readers_see_a_snapshot_while_a_writer_is_mid_transaction() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    db.execute("INSERT INTO t (v) VALUES ('old')", tenant_params![])
        .await
        .expect("seed");

    let mut writer = db.begin(TxMode::Write).await.expect("begin write");
    writer
        .execute("INSERT INTO t (v) VALUES ('new')", tenant_params![])
        .await
        .expect("insert");

    // Autocommit reads are not blocked behind the open write transaction.
    let during = timeout(
        Duration::from_secs(2),
        db.query("SELECT count(*) FROM t", tenant_params![]),
    )
    .await
    .expect("read must not queue behind the writer")
    .expect("query");
    assert_eq!(during[0].i64(0).expect("n"), 1);

    let mut reader = timeout(Duration::from_secs(2), db.begin(TxMode::Read))
        .await
        .expect("read begin must not queue behind the writer")
        .expect("begin read");
    let first = reader
        .query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("first");
    assert_eq!(first[0].i64(0).expect("n"), 1);

    // Read transactions cannot write.
    let err = reader
        .execute("INSERT INTO t (v) VALUES ('nope')", tenant_params![])
        .await;
    assert!(err.is_err(), "read tx must reject writes");

    writer.commit().await.expect("commit");
    assert_eq!(count(&db, "t").await, 2);
    let again = reader
        .query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("again");
    assert_eq!(again[0].i64(0).expect("n"), 1, "snapshot is stable");
    reader.commit().await.expect("end read");
}

#[tokio::test]
async fn read_connections_can_be_disabled() {
    let dir = TempDir::new().expect("tmp");
    let db = open_with(
        &dir,
        "a.db",
        TenantDbOptions::default().with_read_connections(0),
    )
    .await;
    db.execute("INSERT INTO t (v) VALUES ('x')", tenant_params![])
        .await
        .expect("seed");
    let mut tx = db.begin(TxMode::Read).await.expect("begin read");
    let rows = tx
        .query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("read");
    assert_eq!(rows[0].i64(0).expect("n"), 1);
    tx.commit().await.expect("end");
}

#[tokio::test]
async fn reentrant_write_begin_fails_fast() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    let db2 = db.clone();
    reentrancy_scope(async move {
        let tx = db2.begin(TxMode::Write).await.expect("first");
        let err = timeout(Duration::from_secs(1), db2.begin(TxMode::Write))
            .await
            .expect("must not queue behind itself")
            .expect_err("re-entrant");
        assert!(
            matches!(err, TenantDbError::ReentrantTransaction),
            "{err:?}"
        );
        let err = timeout(
            Duration::from_secs(1),
            db2.execute("CREATE TABLE z (a INTEGER)", tenant_params![]),
        )
        .await
        .expect("no deadlock")
        .expect_err("re-entrant execute");
        assert!(
            matches!(err, TenantDbError::ReentrantTransaction),
            "{err:?}"
        );
        let err = db2
            .transaction(|_| Ok::<_, TenantDbError>(()))
            .await
            .expect_err("re-entrant closure tx");
        assert!(
            matches!(err, TenantDbError::ReentrantTransaction),
            "{err:?}"
        );
        tx.commit().await.expect("commit");
        // Released: the same task can begin again.
        db2.begin(TxMode::Write)
            .await
            .expect("second")
            .rollback()
            .await
            .expect("rollback");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reentrancy_is_per_task_and_spawned_tasks_do_not_inherit_it() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    let parent_db = db.clone();
    tokio::spawn(async move {
        let tx = parent_db.begin(TxMode::Write).await.expect("parent begin");
        let err = parent_db.begin(TxMode::Write).await.expect_err("same task");
        assert!(
            matches!(err, TenantDbError::ReentrantTransaction),
            "{err:?}"
        );

        // A spawned child is a different task: it queues (not re-entrant) and
        // proceeds once the parent commits.
        let child_db = parent_db.clone();
        let child = tokio::spawn(async move {
            child_db
                .begin(TxMode::Write)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        sleep(Duration::from_millis(50)).await;
        assert!(!child.is_finished(), "child waits for the writer");
        tx.commit().await.expect("commit");
        child.await.expect("join").expect("child begin");
    })
    .await
    .expect("parent");
}

#[tokio::test]
async fn commit_whose_reply_is_lost_reports_outcome_unknown() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "a.db").await;
    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    tx.execute("INSERT INTO t (v) VALUES ('maybe')", tenant_params![])
        .await
        .expect("insert");
    db.inject_drop_next_commit_reply();
    let err = tx.commit().await.expect_err("reply lost");
    assert!(
        matches!(err, TenantDbError::CommitOutcomeUnknown),
        "{err:?}"
    );
    assert!(!err.is_retryable());
    // The data did commit; a retrying caller must verify, not assume.
    assert_eq!(count(&db, "t").await, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn interactive_transactions_do_not_stall_the_async_runtime() {
    let dir = TempDir::new().expect("tmp");
    let db = open_plain(&dir, "big.db").await;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_in = Arc::clone(&stop);
    let ticker = tokio::spawn(async move {
        let mut tick = interval(Duration::from_millis(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = Instant::now();
        let mut worst = Duration::ZERO;
        let mut ticks = 0_u32;
        while !stop_in.load(Ordering::Acquire) {
            tick.tick().await;
            let now = Instant::now();
            worst = worst.max(now - last);
            last = now;
            ticks += 1;
        }
        (worst, ticks)
    });
    sleep(Duration::from_millis(20)).await;

    let mut tx = db.begin(TxMode::Write).await.expect("begin");
    for i in 0..5_000_i64 {
        tx.execute(
            "INSERT INTO t (v) VALUES (?1)",
            tenant_params![format!("payload-{i:0>200}")],
        )
        .await
        .expect("insert");
    }
    tx.commit().await.expect("commit");
    stop.store(true, Ordering::Release);
    let (worst, ticks) = ticker.await.expect("ticker");

    assert_eq!(count(&db, "t").await, 5_000);
    assert!(ticks > 10, "ticker ran ({ticks} ticks)");
    assert!(
        worst < Duration::from_millis(100),
        "runtime stalled: worst tick gap {worst:?}"
    );
}
