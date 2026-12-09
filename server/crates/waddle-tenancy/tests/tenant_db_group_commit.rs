//! Group commit: queued write-transaction commands share one transaction and
//! one `COMMIT`, with per-member isolation and acknowledgement after commit.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::task::JoinHandle;
use waddle_tenancy::tenant_db::{Tx, TxMode};
use waddle_tenancy::tenant_params;
use waddle_tenancy::{TenantDb, TenantDbError, TenantDbOptions};

type Outcome<T> = Result<T, TenantDbError>;

/// Default options with a budget no test can exhaust (a panic's backtrace alone
/// can take longer than the default 10 ms), so batch boundaries in these tests
/// come from the cap, the queue and the message kinds only.
fn base() -> TenantDbOptions {
    TenantDbOptions::default().with_group_commit_budget(Duration::from_secs(60))
}

async fn open(dir: &TempDir, opts: TenantDbOptions) -> TenantDb {
    let db = TenantDb::open(dir.path().join("g.db"), opts)
        .await
        .expect("open");
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT NOT NULL)",
        tenant_params![],
    )
    .await
    .expect("create t");
    db.execute("CREATE TABLE uniq (u TEXT PRIMARY KEY)", tenant_params![])
        .await
        .expect("create uniq");
    db
}

async fn open_existing(dir: &TempDir) -> TenantDb {
    TenantDb::open(dir.path().join("g.db"), base())
        .await
        .expect("reopen")
}

/// A closure inserting `v` into `t`.
fn insert(v: &'static str) -> impl FnOnce(&mut Tx<'_>) -> Outcome<()> + Send + 'static {
    move |tx| {
        tx.execute("INSERT INTO t (v) VALUES (?1)", tenant_params![v])?;
        Ok(())
    }
}

fn explode() -> Outcome<()> {
    panic!("member boom")
}

/// Poll `request` once, which sends it to the owner thread's mailbox, then
/// let it finish in the background. Requests queued this way while a gate
/// transaction is held are served in the order they were queued, with no
/// dependence on timing.
async fn queued<Fut>(request: Fut) -> JoinHandle<Fut::Output>
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let mut request = Box::pin(request);
    let first = std::future::poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx))).await;
    match first {
        Poll::Ready(output) => tokio::spawn(async move { output }),
        Poll::Pending => tokio::spawn(request),
    }
}

/// Queue a write command; it is in the mailbox when this returns.
async fn queue<T, F>(db: &TenantDb, f: F) -> JoinHandle<Outcome<T>>
where
    T: Send + 'static,
    F: FnOnce(&mut Tx<'_>) -> Outcome<T> + Send + 'static,
{
    let db = db.clone();
    queued(async move { db.transaction(f).await }).await
}

/// Hold the writer with an interactive transaction; release it with
/// `rollback` so only queued commands change the database.
async fn gate(db: &TenantDb) -> waddle_tenancy::tenant_db::TenantTxHandle {
    db.begin(TxMode::Write).await.expect("gate")
}

async fn release(gate: waddle_tenancy::tenant_db::TenantTxHandle) {
    gate.rollback().await.expect("release gate");
}

async fn values(db: &TenantDb) -> Vec<String> {
    db.query("SELECT v FROM t ORDER BY id", tenant_params![])
        .await
        .expect("select")
        .iter()
        .map(|r| r.text(0).expect("text").to_owned())
        .collect()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_commands_commit_in_one_batch() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let mut handles = Vec::new();
    for name in names {
        handles.push(queue(&db, insert(name)).await);
    }
    release(g).await;
    for h in handles {
        h.await.expect("join").expect("member");
    }

    let after = db.tx_stats();
    assert_eq!(
        after.commits - before.commits,
        1,
        "one COMMIT for the batch"
    );
    assert_eq!(after.batch_members - before.batch_members, 8);
    assert_eq!(after.max_batch, 8);
    assert_eq!(values(&db).await, strs(&names));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replies_wait_for_the_batch_commit() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let last_done = Arc::new(AtomicBool::new(false));

    let g = gate(&db).await;
    let early = queue(&db, insert("early")).await;
    let flag = Arc::clone(&last_done);
    let slow = queue(&db, move |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('slow')", tenant_params![])?;
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::Release);
        Ok::<_, TenantDbError>(())
    })
    .await;
    release(g).await;

    early.await.expect("join").expect("early");
    assert!(
        last_done.load(Ordering::Acquire),
        "the first member was acknowledged before the batch's last closure finished"
    );
    slow.await.expect("join").expect("slow");
    assert_eq!(values(&db).await, strs(&["early", "slow"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_and_panicking_members_are_isolated() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let ok1 = queue(&db, insert("ok1")).await;
    let failing = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('failed')", tenant_params![])?;
        tx.execute("INSERT INTO missing_table VALUES (1)", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let ok2 = queue(&db, insert("ok2")).await;
    let panicking = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('panicked')", tenant_params![])?;
        explode()
    })
    .await;
    let ok3 = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('ok3')", tenant_params![])?;
        let rows = tx.query("SELECT count(*) FROM t", tenant_params![])?;
        rows[0].i64(0)
    })
    .await;
    release(g).await;

    ok1.await.expect("join").expect("ok1");
    assert!(matches!(
        failing.await.expect("join"),
        Err(TenantDbError::Sql(_))
    ));
    ok2.await.expect("join").expect("ok2");
    match panicking.await.expect("join") {
        Err(TenantDbError::Panicked(m)) => assert!(m.contains("member boom"), "{m}"),
        other => panic!("expected Panicked, got {other:?}"),
    }
    // Its own rows only: ok1, ok2 and itself were visible to it.
    assert_eq!(ok3.await.expect("join").expect("ok3"), 3);

    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 1, "all five shared a batch");
    assert_eq!(after.batch_members - before.batch_members, 5);
    assert_eq!(values(&db).await, strs(&["ok1", "ok2", "ok3"]));

    // The connection is healthy afterwards.
    db.transaction(insert("after")).await.expect("after");
    assert_eq!(values(&db).await.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_first_member_does_not_fail_the_ones_behind_it() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let failing = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('first')", tenant_params![])?;
        Err::<(), _>(TenantDbError::Sql("first member refused".to_owned()))
    })
    .await;
    let mut rest = Vec::new();
    for name in ["x", "y", "z"] {
        rest.push(queue(&db, insert(name)).await);
    }
    release(g).await;

    assert!(matches!(
        failing.await.expect("join"),
        Err(TenantDbError::Sql(m)) if m == "first member refused"
    ));
    for h in rest {
        h.await.expect("join").expect("later member");
    }
    let after = db.tx_stats();
    // The failed first member rolled back alone; the other three then shared
    // the next batch.
    assert_eq!(after.commits - before.commits, 1);
    assert_eq!(after.batch_members - before.batch_members, 4);
    assert_eq!(values(&db).await, strs(&["x", "y", "z"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_batch_commit_fails_every_member_and_acknowledges_none() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let ok1 = queue(&db, insert("a")).await;
    let failing = queue(&db, |_tx| {
        Err::<(), _>(TenantDbError::Constraint("own failure".to_owned()))
    })
    .await;
    let ok2 = queue(&db, insert("b")).await;
    let ok3 = queue(&db, insert("c")).await;
    db.inject_fail_next_batch_commit();
    release(g).await;

    for h in [ok1, ok2, ok3] {
        match h.await.expect("join") {
            Err(TenantDbError::Sql(m)) => assert!(m.contains("injected"), "{m}"),
            other => panic!("a member of a failed commit was told {other:?}"),
        }
    }
    // The member that failed on its own keeps its own error.
    assert!(matches!(
        failing.await.expect("join"),
        Err(TenantDbError::Constraint(m)) if m == "own failure"
    ));
    assert_eq!(values(&db).await, Vec::<String>::new());
    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 1);

    // The writer is usable and the fault was one-shot.
    db.transaction(insert("later")).await.expect("later");
    assert_eq!(values(&db).await, strs(&["later"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cap_splits_a_queue_into_ordered_batches() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base().with_group_commit_max(4)).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let names: Vec<&'static str> = vec!["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let mut handles = Vec::new();
    for name in &names {
        handles.push(queue(&db, insert(name)).await);
    }
    release(g).await;
    for h in handles {
        h.await.expect("join").expect("member");
    }

    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 3, "4 + 4 + 2");
    assert_eq!(after.max_batch, 4);
    assert_eq!(values(&db).await, strs(&names));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cap_of_one_commits_every_command_alone() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base().with_group_commit_max(1)).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let mut handles = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        handles.push(queue(&db, insert(name)).await);
    }
    release(g).await;
    for h in handles {
        h.await.expect("join").expect("member");
    }
    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 5);
    assert_eq!(after.max_batch, 1);
    assert_eq!(values(&db).await, strs(&["a", "b", "c", "d", "e"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_time_budget_stops_a_batch_early() {
    let dir = TempDir::new().expect("tmp");
    let db = open(
        &dir,
        base().with_group_commit_budget(Duration::from_millis(50)),
    )
    .await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let mut handles = Vec::new();
    for name in ["a", "b", "c", "d"] {
        handles.push(
            queue(&db, move |tx| {
                std::thread::sleep(Duration::from_millis(80));
                tx.execute("INSERT INTO t (v) VALUES (?1)", tenant_params![name])?;
                Ok::<_, TenantDbError>(())
            })
            .await,
        );
    }
    release(g).await;
    for h in handles {
        h.await.expect("join").expect("member");
    }
    // The first member alone used the budget: each command commits alone.
    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 4);
    assert_eq!(values(&db).await, strs(&["a", "b", "c", "d"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_between_transactions_is_not_overtaken() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let mut handles = Vec::new();
    for name in ["tx1", "tx2", "tx3"] {
        handles.push(queue(&db, insert(name)).await);
    }
    let job_db = db.clone();
    let job = queued(async move {
        job_db
            .execute("INSERT INTO t (v) VALUES ('job')", tenant_params![])
            .await
    })
    .await;
    for name in ["tx4", "tx5"] {
        handles.push(queue(&db, insert(name)).await);
    }
    release(g).await;
    job.await.expect("join").expect("job");
    for h in handles {
        h.await.expect("join").expect("member");
    }

    assert_eq!(
        values(&db).await,
        strs(&["tx1", "tx2", "tx3", "job", "tx4", "tx5"])
    );
    let after = db.tx_stats();
    assert_eq!(
        after.commits - before.commits,
        2,
        "the job ends the first batch"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn members_may_use_their_own_savepoints() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let first = queue(&db, insert("first")).await;
    let inner = queue(&db, |tx| {
        tx.execute("SAVEPOINT waddle_source_alias_candidate", tenant_params![])?;
        tx.execute(
            "INSERT INTO t (v) VALUES ('inner-undone')",
            tenant_params![],
        )?;
        tx.execute(
            "ROLLBACK TO SAVEPOINT waddle_source_alias_candidate",
            tenant_params![],
        )?;
        tx.execute("INSERT INTO t (v) VALUES ('inner-kept')", tenant_params![])?;
        tx.execute(
            "RELEASE SAVEPOINT waddle_source_alias_candidate",
            tenant_params![],
        )?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    // Fails with its own savepoint still open: all of it is undone.
    let leaky = queue(&db, |tx| {
        tx.execute("SAVEPOINT waddle_source_alias_candidate", tenant_params![])?;
        tx.execute("INSERT INTO t (v) VALUES ('leaky')", tenant_params![])?;
        Err::<(), _>(TenantDbError::Sql("leaky failure".to_owned()))
    })
    .await;
    // Succeeds leaving its savepoint open: the batch's release folds it in.
    let open_end = queue(&db, |tx| {
        tx.execute("SAVEPOINT left_open", tenant_params![])?;
        tx.execute("INSERT INTO t (v) VALUES ('left-open')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let last = queue(&db, insert("last")).await;
    release(g).await;

    first.await.expect("join").expect("first");
    inner.await.expect("join").expect("inner");
    assert!(leaky.await.expect("join").is_err());
    open_end.await.expect("join").expect("open_end");
    last.await.expect("join").expect("last");

    let after = db.tx_stats();
    assert_eq!(after.commits - before.commits, 1);
    assert_eq!(
        values(&db).await,
        strs(&["first", "inner-kept", "left-open", "last"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_change_ends_the_batch_and_statement_caches_stay_correct() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    // Admit `SELECT *` into the writer's statement cache.
    for _ in 0..3 {
        db.transaction(|tx| {
            let rows = tx.query("SELECT * FROM t", tenant_params![])?;
            assert!(rows.iter().all(|r| r.len() == 2));
            Ok::<_, TenantDbError>(())
        })
        .await
        .expect("warm");
    }
    let before = db.tx_stats();

    let g = gate(&db).await;
    let a = queue(&db, insert("before-ddl")).await;
    let ddl = queue(&db, |tx| {
        tx.execute("ALTER TABLE t ADD COLUMN extra TEXT", tenant_params![])?;
        tx.execute(
            "INSERT INTO t (v, extra) VALUES ('ddl-row', 'x')",
            tenant_params![],
        )?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let width = queue(&db, |tx| {
        let rows = tx.query("SELECT * FROM t ORDER BY id", tenant_params![])?;
        Ok::<_, TenantDbError>((rows.len(), rows.first().map_or(0, |r| r.len())))
    })
    .await;
    let c = queue(&db, insert("after-ddl")).await;
    release(g).await;

    a.await.expect("join").expect("a");
    ddl.await.expect("join").expect("ddl");
    // Rows of `before-ddl` and `ddl-row`, three columns each.
    assert_eq!(width.await.expect("join").expect("width"), (2, 3));
    c.await.expect("join").expect("c");

    let after = db.tx_stats();
    assert_eq!(
        after.commits - before.commits,
        2,
        "the DDL member closed its batch; the two behind it formed the next"
    );
    let rows = db
        .query("SELECT * FROM t ORDER BY id", tenant_params![])
        .await
        .expect("select *");
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|r| r.len() == 3),
        "cached SELECT * is stale"
    );
    assert!(db.stmt_cache_stats().schema_epoch_changes > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rolled_back_schema_change_leaves_the_batch_and_caches_sound() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    for _ in 0..3 {
        db.query("SELECT * FROM t", tenant_params![])
            .await
            .expect("warm");
    }
    let g = gate(&db).await;
    let a = queue(&db, insert("a")).await;
    let ddl_fail = queue(&db, |tx| {
        tx.execute("ALTER TABLE t ADD COLUMN gone TEXT", tenant_params![])?;
        Err::<(), _>(TenantDbError::Sql("undo the ddl".to_owned()))
    })
    .await;
    let b = queue(&db, insert("b")).await;
    release(g).await;
    a.await.expect("join").expect("a");
    assert!(ddl_fail.await.expect("join").is_err());
    b.await.expect("join").expect("b");

    let rows = db
        .query("SELECT * FROM t ORDER BY id", tenant_params![])
        .await
        .expect("select");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|r| r.len() == 2),
        "the undone column leaked"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closure_cannot_end_the_shared_transaction() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let before = db.tx_stats();

    let g = gate(&db).await;
    let a = queue(&db, insert("a")).await;
    let commits = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('c')", tenant_params![])?;
        tx.execute("COMMIT", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let rolls_back = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('r')", tenant_params![])?;
        tx.query("ROLLBACK", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let script = queue(&db, |tx| {
        tx.execute_batch("INSERT INTO t (v) VALUES ('s'); END TRANSACTION;")?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    // A trigger body ends in a bare END; that is not a transaction statement.
    let trigger = queue(&db, |tx| {
        tx.execute_batch(
            "CREATE TABLE audit (n INTEGER); \
             CREATE TRIGGER audit_t AFTER INSERT ON t BEGIN INSERT INTO audit VALUES (new.id); END;",
        )?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    let d = queue(&db, insert("d")).await;
    release(g).await;

    a.await.expect("join").expect("a");
    for refused in [commits, rolls_back, script] {
        assert!(
            matches!(
                refused.await.expect("join"),
                Err(TenantDbError::TransactionEnded)
            ),
            "a closure ended the shared transaction"
        );
    }
    trigger.await.expect("join").expect("trigger");
    d.await.expect("join").expect("d");

    assert_eq!(values(&db).await, strs(&["a", "d"]));
    let audited = db
        .query("SELECT count(*) FROM audit", tenant_params![])
        .await
        .expect("audit");
    assert_eq!(audited[0].i64(0).expect("n"), 1, "the trigger fired once");
    // The trigger's DDL closed the first batch; `d` committed in the next.
    assert_eq!(db.tx_stats().commits - before.commits, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_the_engine_ends_the_transaction_for_is_reported_to_all() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    db.execute("INSERT INTO uniq VALUES ('dup')", tenant_params![])
        .await
        .expect("seed");

    let g = gate(&db).await;
    let a = queue(&db, insert("a")).await;
    // `OR ROLLBACK` makes the engine roll back the whole transaction.
    let aborts = queue(&db, |tx| {
        tx.execute("INSERT INTO t (v) VALUES ('b')", tenant_params![])?;
        tx.execute(
            "INSERT OR ROLLBACK INTO uniq VALUES ('dup')",
            tenant_params![],
        )?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    release(g).await;

    // The first member's work was swept away with the transaction: it is not
    // told it succeeded.
    assert!(
        matches!(
            a.await.expect("join"),
            Err(TenantDbError::CommitOutcomeUnknown)
        ),
        "an acknowledged member lost its work"
    );
    assert!(aborts.await.expect("join").is_err());
    assert_eq!(values(&db).await, Vec::<String>::new());
    db.transaction(insert("healthy")).await.expect("recovered");
    assert_eq!(values(&db).await, strs(&["healthy"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_that_went_away_is_skipped() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let ran = Arc::new(AtomicU64::new(0));

    let g = gate(&db).await;
    let a = queue(&db, insert("a")).await;
    let counter = Arc::clone(&ran);
    let gone = queue(&db, move |tx| {
        counter.fetch_add(1, Ordering::SeqCst);
        tx.execute("INSERT INTO t (v) VALUES ('gone')", tenant_params![])?;
        Ok::<_, TenantDbError>(())
    })
    .await;
    gone.abort();
    let _ = gone.await;
    let c = queue(&db, insert("c")).await;
    release(g).await;

    a.await.expect("join").expect("a");
    c.await.expect("join").expect("c");
    assert_eq!(ran.load(Ordering::SeqCst), 0, "an abandoned closure ran");
    assert_eq!(values(&db).await, strs(&["a", "c"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commands_all_commit_exactly_once() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;
    let started = Instant::now();
    let mut handles = Vec::new();
    for i in 0..64_i64 {
        let db = db.clone();
        handles.push(tokio::spawn(async move {
            db.transaction(move |tx| {
                tx.execute(
                    "INSERT INTO t (v) VALUES (?1)",
                    tenant_params![i.to_string()],
                )?;
                Ok::<_, TenantDbError>(i)
            })
            .await
        }));
    }
    let mut seen = Vec::new();
    for h in handles {
        seen.push(h.await.expect("join").expect("member"));
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..64).collect::<Vec<_>>());
    assert_eq!(values(&db).await.len(), 64);
    let stats = db.tx_stats();
    assert!(stats.commits <= 64, "{stats:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shutdown_queued_behind_a_batch_is_served_after_its_commit() {
    let dir = TempDir::new().expect("tmp");
    let db = open(&dir, base()).await;

    let g = gate(&db).await;
    let a = queue(&db, insert("a")).await;
    let b = queue(&db, insert("b")).await;
    let closer = db.clone();
    let close = queued(async move { closer.close().await }).await;
    release(g).await;

    a.await.expect("join").expect("a");
    b.await.expect("join").expect("b");
    close.await.expect("join").expect("close");

    let reopened = open_existing(&dir).await;
    assert_eq!(values(&reopened).await, strs(&["a", "b"]));
}
