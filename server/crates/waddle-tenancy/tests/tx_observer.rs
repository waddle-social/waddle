//! The owner thread reports writer hold, wait, statement count and gaps per
//! call site (#3312).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::time::sleep;
use waddle_tenancy::tenant_db::{set_tx_observer, TxMode};
use waddle_tenancy::tenant_params;
use waddle_tenancy::{
    BatchEnd, BatchReport, JobReport, TenantDb, TenantDbOptions, TxEnd, TxObserver, TxReport,
    TxSite,
};

struct Capture {
    txs: Mutex<Vec<TxReport>>,
    jobs: Mutex<Vec<JobReport>>,
    batches: Mutex<Vec<BatchReport>>,
}

static CAPTURE: Capture = Capture {
    txs: Mutex::new(Vec::new()),
    jobs: Mutex::new(Vec::new()),
    batches: Mutex::new(Vec::new()),
};

impl TxObserver for Capture {
    fn tx_finished(&self, report: &TxReport) {
        lock(&self.txs).push(*report);
    }

    fn job_finished(&self, report: &JobReport) {
        lock(&self.jobs).push(*report);
    }

    fn batch_finished(&self, report: &BatchReport) {
        lock(&self.batches).push(*report);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().expect("capture lock")
}

fn install() {
    // Another test in this process may have installed it already.
    let _ = set_tx_observer(&CAPTURE);
}

/// The label of the line this is called on.
#[track_caller]
fn here() -> &'static str {
    TxSite::caller().label()
}

async fn tx_report(site: &str) -> TxReport {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(found) = lock(&CAPTURE.txs)
            .iter()
            .find(|r| r.site.label() == site)
            .copied()
        {
            return found;
        }
        assert!(Instant::now() < deadline, "no tx report for {site}");
        sleep(Duration::from_millis(10)).await;
    }
}

async fn open(dir: &TempDir, opts: TenantDbOptions) -> TenantDb {
    let db = TenantDb::open(dir.path().join("t.db"), opts)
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

/// Keep the writer thread busy. Only called from write closures, which run
/// on the tenant's writer thread and never on an async worker.
fn hold_writer(time: Duration) {
    std::thread::sleep(time);
}

#[tokio::test]
async fn committed_transaction_reports_hold_statements_and_gap() {
    install();
    let dir = TempDir::new().expect("tempdir");
    let db = open(&dir, TenantDbOptions::default()).await;

    let (site, mut tx) = (here(), db.begin(TxMode::Write).await.expect("begin"));
    tx.execute("INSERT INTO t (v) VALUES ('a')", tenant_params![])
        .await
        .expect("insert");
    tx.query("SELECT count(*) FROM t", tenant_params![])
        .await
        .expect("select");
    sleep(Duration::from_millis(150)).await;
    tx.commit().await.expect("commit");

    assert!(
        site.starts_with("tenancy/tests/tx_observer.rs:"),
        "label is crate-relative: {site}"
    );
    let report = tx_report(site).await;
    assert_eq!(report.end, TxEnd::Commit);
    assert_eq!(report.statements, 2);
    assert!(report.hold >= Duration::from_millis(140), "{report:?}");
    assert!(report.max_gap >= Duration::from_millis(140), "{report:?}");
    assert!(report.wait < report.hold, "{report:?}");
}

#[tokio::test]
async fn second_begin_measures_its_wait_behind_the_holder() {
    install();
    let dir = TempDir::new().expect("tempdir");
    let db = open(&dir, TenantDbOptions::default()).await;

    let (holder_site, holder) = (here(), db.begin(TxMode::Write).await.expect("begin"));
    let d = db.clone();
    let waiter = tokio::spawn(async move {
        let (site, tx) = (here(), d.begin(TxMode::Write).await.expect("begin"));
        tx.commit().await.expect("commit waiter");
        site
    });
    sleep(Duration::from_millis(200)).await;
    holder.commit().await.expect("commit holder");
    let waiter_site = waiter.await.expect("waiter task");

    assert_ne!(holder_site, waiter_site);
    let waiter_report = tx_report(waiter_site).await;
    assert!(
        waiter_report.wait >= Duration::from_millis(150),
        "{waiter_report:?}"
    );
    assert_eq!(waiter_report.end, TxEnd::Commit);
    assert_eq!(waiter_report.statements, 0);
    let holder_report = tx_report(holder_site).await;
    assert!(
        holder_report.wait < Duration::from_millis(100),
        "{holder_report:?}"
    );
    assert!(holder_report.hold >= Duration::from_millis(190));
}

#[tokio::test]
async fn rollback_drop_and_idle_timeout_are_distinct_outcomes() {
    install();
    let dir = TempDir::new().expect("tempdir");
    let db = open(
        &dir,
        TenantDbOptions::default().with_tx_idle_timeout(Duration::from_millis(200)),
    )
    .await;

    let (rolled, tx) = (here(), db.begin(TxMode::Write).await.expect("begin"));
    tx.rollback().await.expect("rollback");
    let (dropped, tx) = (here(), db.begin(TxMode::Write).await.expect("begin"));
    drop(tx);
    let (idled, tx) = (here(), db.begin(TxMode::Write).await.expect("begin"));
    sleep(Duration::from_millis(500)).await;
    drop(tx);

    assert_eq!(tx_report(rolled).await.end, TxEnd::Rollback);
    assert_eq!(tx_report(dropped).await.end, TxEnd::Drop);
    let idle = tx_report(idled).await;
    assert_eq!(idle.end, TxEnd::IdleTimeout);
    assert!(idle.max_gap >= Duration::from_millis(200), "{idle:?}");
    assert!(idle.hold >= Duration::from_millis(190), "{idle:?}");
}

#[tokio::test]
async fn autocommit_job_reports_wait_and_run_against_its_site() {
    install();
    let dir = TempDir::new().expect("tempdir");
    let db = open(&dir, TenantDbOptions::default()).await;

    let holder = db.begin(TxMode::Write).await.expect("begin");
    let queued_db = db.clone();
    let queued = tokio::spawn(async move {
        let site = here();
        let result = queued_db.execute("INSERT INTO t (v) VALUES ('q')", tenant_params![]);
        (site, result.await)
    });
    sleep(Duration::from_millis(150)).await;
    holder.commit().await.expect("commit");
    let (site, result) = queued.await.expect("task");
    result.expect("insert");

    // The execute call is on the line after `here()`, so match by file only.
    let file = site.rsplit_once(':').map(|(file, _)| file).expect("label");
    let report = lock(&CAPTURE.jobs)
        .iter()
        .filter(|r| r.site.label().starts_with(file))
        .copied()
        .find(|r| r.wait >= Duration::from_millis(100))
        .expect("queued job report");
    assert!(report.run < report.wait, "{report:?}");
}

#[tokio::test]
async fn batched_members_report_per_member_and_one_batch() {
    install();
    let dir = TempDir::new().expect("tempdir");
    // The first member is slow on purpose; a budget it cannot exhaust keeps
    // the second in its batch.
    let options = TenantDbOptions::default().with_group_commit_budget(Duration::from_secs(60));
    let db = open(&dir, options).await;
    let batches_before = lock(&CAPTURE.batches).len();

    let gate = db.begin(TxMode::Write).await.expect("begin");
    let slow_db = db.clone();
    let slow = tokio::spawn(async move {
        slow_db
            .transaction(|tx| {
                tx.execute("INSERT INTO t (v) VALUES ('slow')", tenant_params![])?;
                hold_writer(Duration::from_millis(120));
                Ok::<_, waddle_tenancy::TenantDbError>(())
            })
            .await
    });
    sleep(Duration::from_millis(30)).await;
    let fast_site = TxSite::caller();
    let fast_db = db.clone();
    let fast = tokio::spawn(async move {
        fast_db
            .transaction_at(fast_site, |tx| {
                tx.execute("INSERT INTO t (v) VALUES ('fast')", tenant_params![])?;
                Ok::<_, waddle_tenancy::TenantDbError>(())
            })
            .await
    });
    sleep(Duration::from_millis(30)).await;
    gate.rollback().await.expect("release");
    slow.await.expect("join").expect("slow");
    fast.await.expect("join").expect("fast");

    // The second member waited for the first's closure, and both were
    // acknowledged by one shared COMMIT.
    let fast_report = tx_report(fast_site.label()).await;
    assert_eq!(fast_report.end, TxEnd::Commit);
    assert_eq!(fast_report.statements, 1);
    assert!(
        fast_report.wait >= Duration::from_millis(100),
        "{fast_report:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found = lock(&CAPTURE.batches)
            .get(batches_before..)
            .is_some_and(|b| {
                b.iter()
                    .any(|r| r.size == 2 && r.end == BatchEnd::Committed)
            });
        if found {
            break;
        }
        assert!(Instant::now() < deadline, "no batch report");
        sleep(Duration::from_millis(10)).await;
    }
}
