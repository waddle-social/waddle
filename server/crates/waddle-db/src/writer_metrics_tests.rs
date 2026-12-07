//! The writer-occupancy histograms (#3312) carry the call site that began the
//! transaction, through the `Database` and typed-entry wrappers.

use std::time::Duration;

use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support::{self, MetricsTestGuard};

use super::{Database, TxSite};
use crate::typed_entry::begin_unattested_raw_writer as raw;

/// The label of the line this is called on.
#[track_caller]
fn here() -> &'static str {
    TxSite::caller().label()
}

/// Wait for the owner thread's report, which follows the caller's reply.
async fn hold_count(guard: &MetricsTestGuard, site: &str, outcome: &str) -> u64 {
    for _ in 0..200 {
        let found = guard.histogram_count(
            "waddle.db.writer.hold",
            &[("site", site), ("outcome", outcome)],
        );
        if let Some(count) = found.filter(|count| *count > 0) {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_transaction_is_recorded_with_its_site_and_outcome() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let directory = tempfile::tempdir().expect("directory");
    let db = Database::open_local("writer-metrics", directory.path().join("m.db"))
        .await
        .expect("database");

    let (held_site, mut held) = (here(), db.begin().await.expect("begin"));
    let waiting_db = db.clone();
    let waiter = tokio::spawn(async move {
        let (site, tx) = (here(), waiting_db.begin_immediate().await.expect("begin"));
        tx.commit().await.expect("commit waiter");
        site
    });
    held.execute("CREATE TABLE IF NOT EXISTS m (id INTEGER)", ())
        .await
        .expect("create");
    held.execute("INSERT INTO m (id) VALUES (1)", ())
        .await
        .expect("insert");
    tokio::time::sleep(Duration::from_millis(250)).await;
    held.commit().await.expect("commit");
    let waiter_site = waiter.await.expect("waiter");
    let (dropped_site, dropped) = (here(), db.begin().await.expect("begin"));
    drop(dropped);

    assert!(
        held_site.starts_with("db/writer_metrics_tests.rs:"),
        "crate-relative label of the real caller, not a wrapper: {held_site}"
    );
    assert_eq!(hold_count(&guard, held_site, "commit").await, 1);
    assert_eq!(hold_count(&guard, waiter_site, "commit").await, 1);
    assert_eq!(hold_count(&guard, dropped_site, "drop").await, 1);

    let hold = guard
        .histogram_sum(
            "waddle.db.writer.hold",
            &[("site", held_site), ("outcome", "commit")],
        )
        .expect("hold sum");
    assert!(hold >= 0.2, "held across the sleep: {hold}");
    assert_eq!(
        guard.histogram_sum("waddle.db.tx.statements", &[("site", held_site)]),
        Some(2.0)
    );
    let gap = guard
        .histogram_sum("waddle.db.tx.max_gap", &[("site", held_site)])
        .expect("gap sum");
    assert!(gap >= 0.2, "idle gap before commit: {gap}");
    // The second begin queued behind the held transaction for its remainder.
    let wait = guard
        .histogram_sum("waddle.db.writer.wait", &[("site", waiter_site)])
        .expect("wait sum");
    assert!(wait >= 0.15, "waited for the writer: {wait}");
    assert!(
        guard
            .histogram_sum("waddle.db.writer.wait", &[("site", held_site)])
            .expect("holder wait")
            < 0.1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_entry_writer_and_autocommit_jobs_keep_the_outer_caller() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let directory = tempfile::tempdir().expect("directory");
    let db = Database::open_local("writer-metrics-typed", directory.path().join("t.db"))
        .await
        .expect("database");

    let (site, tx) = (here(), raw(&db).await.expect("begin"));
    tx.rollback().await.expect("rollback");
    assert_eq!(hold_count(&guard, site, "rollback").await, 1);

    let c = db.guard().await.expect("guard");
    let (js, job) = (here(), c.execute("CREATE TABLE j (id INTEGER)", ()).await);
    job.expect("job");
    for _ in 0..200 {
        if guard
            .histogram_count("waddle.db.job.run", &[("site", js)])
            .is_some()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no job report");
}
