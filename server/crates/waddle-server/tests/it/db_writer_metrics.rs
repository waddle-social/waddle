//! The tenant database writer histograms (#3312) carry the real outer caller
//! of an ingress transaction, not the `ingress_uow` wrapper that began it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::writer_queue::queued;
use waddle_server::config::LineageConfig;
use waddle_server::db::{lineage, Database, DatabaseConfig};
use waddle_server::ingress_uow::{
    DbRetryClass, IngressUnitOfWork, IngressUowError, IngressWrite, Settle,
};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

/// The label of the line this is called on.
#[track_caller]
fn here() -> &'static str {
    waddle_db::TxSite::caller().label()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_transaction_is_labelled_with_its_outer_caller() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let config = DatabaseConfig::new(":memory:");
    let db = Database::from_config("writer-metrics", &config)
        .await
        .expect("database");
    let uow = enrolled_uow(db).await;
    let bounds = (Duration::from_millis(100), Duration::from_millis(250));

    let (site, tx) = (here(), uow.begin_with_timeouts(bounds.0, bounds.1).await);
    let tx = tx.expect("begin");
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.commit().await.expect("commit");

    assert!(
        site.starts_with("server/tests/it/db_writer_metrics.rs:"),
        "label names the test, not ingress_uow/mod.rs: {site}"
    );
    for _ in 0..200 {
        if let Some(count) = guard.histogram_count(
            "waddle.db.writer.hold",
            &[("site", site), ("outcome", "commit")],
        ) {
            assert_eq!(count, 1);
            let hold = guard
                .histogram_sum("waddle.db.writer.hold", &[("site", site)])
                .expect("hold");
            assert!(hold >= 0.05, "held across the sleep: {hold}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no writer hold sample for {site}");
}

/// A unit of work over `db` after enrolling a fresh deployment lineage.
async fn enrolled_uow(db: Database) -> IngressUnitOfWork {
    let lineage_config = LineageConfig {
        deployment_uuid: Some(lineage::DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    lineage::enroll(&db, &lineage_config)
        .await
        .expect("lineage");
    IngressUnitOfWork::open(db, lineage_config).expect("uow")
}

/// A durable database, so the command attests its lineage, with a scratch
/// table the commands write to.
async fn durable_uow(name: &str) -> (tempfile::TempDir, Database, IngressUnitOfWork) {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("command.db");
    let db = Database::from_config(name, &DatabaseConfig::new(path.to_string_lossy()))
        .await
        .expect("database");
    let uow = enrolled_uow(db.clone()).await;
    db.guard()
        .await
        .expect("guard")
        .execute(
            "CREATE TABLE command_rows (id INTEGER PRIMARY KEY, note TEXT)",
            (),
        )
        .await
        .expect("table");
    (directory, db, uow)
}

async fn row_count(db: &Database) -> i64 {
    let mut rows = db
        .guard()
        .await
        .expect("guard")
        .query("SELECT COUNT(*) FROM command_rows", ())
        .await
        .expect("count");
    rows.next()
        .await
        .expect("next")
        .expect("row")
        .get::<i64>(0)
        .expect("decode")
}

const COMMAND_WAIT: Duration = Duration::from_secs(1);

fn commit_two(write: &mut IngressWrite<'_, '_, '_>) -> Result<Settle<u8>, IngressUowError> {
    let tx = write.test_transaction_mut();
    tx.execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
    tx.execute("INSERT INTO command_rows (id, note) VALUES (2, 'b')", ())?;
    Ok(Settle::Commit(7))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_command_is_one_write_transaction_at_its_caller() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-site").await;

    // One line, so `here` and the call share a location.
    let (site, value) = (here(), uow.write_command(COMMAND_WAIT, commit_two).await);
    assert_eq!(value.expect("command"), 7);
    assert!(
        site.starts_with("server/tests/it/db_writer_metrics.rs:"),
        "label names the caller of the command: {site}"
    );

    assert_eq!(guard.writer_hold_count(site, "commit").await, 1);
    // The epoch lock, the lineage row-shape and row reads, and the two inserts:
    // the entry's statements run inside the same transaction as the command's.
    assert_eq!(guard.writer_statements(site), Some(5.0));
    assert_eq!(row_count(&db).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_in_memory_command_locks_the_epoch_but_attests_no_lineage() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let db = Database::from_config("command-memory", &DatabaseConfig::new(":memory:"))
        .await
        .expect("database");
    let uow = IngressUnitOfWork::open(
        db,
        LineageConfig {
            deployment_uuid: None,
            action: None,
        },
    )
    .expect("uow");
    let site = waddle_db::TxSite::caller();
    uow.write_command_at(site, COMMAND_WAIT, |write| {
        assert!(matches!(
            write.lineage(),
            waddle_server::ingress_uow::IngressLineage::Ephemeral
        ));
        Ok(Settle::Commit(()))
    })
    .await
    .expect("command");
    assert_eq!(guard.writer_hold_count(site.label(), "commit").await, 1);
    assert_eq!(guard.writer_statements(site.label()), Some(1.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_err_rolls_the_command_back() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-err").await;
    let site = waddle_db::TxSite::caller();
    let result = uow
        .write_command_at(site, COMMAND_WAIT, |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            Err::<Settle<()>, _>(IngressUowError::EffectIntentConflict)
        })
        .await;
    assert!(matches!(result, Err(IngressUowError::EffectIntentConflict)));
    assert_eq!(row_count(&db).await, 0, "the insert rolled back");
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_rolls_the_command_back_and_frees_the_writer() {
    let _guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-panic").await;
    let result = uow
        .write_command(COMMAND_WAIT, |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            assert!(!std::hint::black_box(true), "boom");
            Ok(Settle::Commit(()))
        })
        .await;
    match result {
        Err(IngressUowError::Database { cause, .. }) => {
            let cause = cause.expect("cause").to_string();
            assert!(cause.contains("boom"), "{cause}");
        }
        other => panic!("expected the panic as a database error, got {other:?}"),
    }
    assert_eq!(row_count(&db).await, 0, "the insert rolled back");
    uow.write_command(COMMAND_WAIT, |write| {
        write
            .test_transaction_mut()
            .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
        Ok(Settle::Commit(()))
    })
    .await
    .expect("the writer is free after a panic");
    assert_eq!(row_count(&db).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_settle_returns_its_value_without_committing() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-settle").await;
    let site = waddle_db::TxSite::caller();
    let value = uow
        .write_command_at(site, COMMAND_WAIT, |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            Ok(Settle::Rollback("refused"))
        })
        .await
        .expect("command");
    assert_eq!(value, "refused");
    assert_eq!(row_count(&db).await, 0);
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_constraint_failure_is_classified_like_a_statement_on_a_begun_transaction() {
    let _guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-constraint").await;
    let result = uow
        .write_command(COMMAND_WAIT, |write| {
            let tx = write.test_transaction_mut();
            tx.execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            tx.execute("INSERT INTO command_rows (id, note) VALUES (1, 'dup')", ())?;
            Ok(Settle::Commit(()))
        })
        .await;
    let Err(error) = result else {
        panic!("a duplicate key must fail");
    };
    assert!(matches!(
        error,
        IngressUowError::Database {
            retry_class: DbRetryClass::NotRetryable,
            ..
        }
    ));
    assert_eq!(error.retry_class(), DbRetryClass::NotRetryable);

    // The same statements on an interactive transaction fail identically.
    let uow_error = {
        let mut tx = db.begin().await.expect("begin");
        tx.execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())
            .await
            .expect("first insert");
        tx.execute("INSERT INTO command_rows (id, note) VALUES (1, 'dup')", ())
            .await
            .map_err(IngressUowError::from)
            .expect_err("duplicate key")
    };
    assert_eq!(uow_error.retry_class(), error.retry_class());
    assert_eq!(row_count(&db).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupported_epoch_refuses_before_the_command_runs() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-epoch").await;
    db.guard()
        .await
        .expect("guard")
        .execute(
            "UPDATE ingress_protocol_epoch SET epoch = 3, activated_at = '2026-09-06T00:00:00Z', lineage_uuid = '018f47b2-4b2e-7a3a-9a4c-52a5a6a90001' WHERE id = 1",
            (),
        )
        .await
        .expect("set unsupported epoch");
    let ran = Arc::new(AtomicBool::new(false));
    let site = waddle_db::TxSite::caller();
    let flag = Arc::clone(&ran);
    let result = uow
        .write_command_at(site, COMMAND_WAIT, move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(Settle::Commit(()))
        })
        .await;
    assert!(matches!(
        result,
        Err(IngressUowError::EpochUnsupported { .. })
    ));
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 1);
    assert_eq!(guard.writer_statements(site.label()), Some(1.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_lineage_refuses_before_the_command_runs() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-lineage").await;
    db.guard()
        .await
        .expect("guard")
        .execute("DELETE FROM _lineage", ())
        .await
        .expect("remove lineage");
    let ran = Arc::new(AtomicBool::new(false));
    let site = waddle_db::TxSite::caller();
    let flag = Arc::clone(&ran);
    let result = uow
        .write_command_at(site, COMMAND_WAIT, move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(Settle::Commit(()))
        })
        .await;
    assert!(matches!(result, Err(IngressUowError::Lineage(_))));
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_cannot_reach_the_writer_in_time_never_runs() {
    let _guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-deadline").await;
    let held = db.begin().await.expect("hold the writer");
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let started = std::time::Instant::now();
    let result = uow
        .write_command(Duration::from_millis(50), move |write| {
            flag.store(true, Ordering::SeqCst);
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            Ok(Settle::Commit(()))
        })
        .await;
    assert!(matches!(result, Err(IngressUowError::Timeout)));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the deadline, not the holder, ended the wait: {:?}",
        started.elapsed()
    );
    held.rollback().await.expect("release the writer");
    // The writer is free; the withdrawn command must not run now.
    uow.write_command(COMMAND_WAIT, |_| Ok(Settle::Commit(())))
        .await
        .expect("a later command runs");
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(row_count(&db).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_default_command_is_one_write_transaction_with_the_entry_of_a_bounded_one() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-default").await;

    // One line, so `here` and the call share a location.
    let (site, value) = (here(), uow.write_command_default(commit_two).await);
    assert_eq!(value.expect("command"), 7);
    assert!(
        site.starts_with("server/tests/it/db_writer_metrics.rs:"),
        "label names the caller of the command: {site}"
    );

    assert_eq!(guard.writer_hold_count(site, "commit").await, 1);
    assert_eq!(guard.writer_statements(site), Some(5.0));
    assert_eq!(row_count(&db).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_default_command_rolls_back_like_a_bounded_one() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-default-settle").await;
    let site = waddle_db::TxSite::caller();
    let value = uow
        .write_command_default_at(site, |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (1, 'a')", ())?;
            Ok(Settle::Rollback("refused"))
        })
        .await
        .expect("command");
    assert_eq!(value, "refused");
    let failed = uow
        .write_command_default_at(site, |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO command_rows (id, note) VALUES (2, 'b')", ())?;
            Err::<Settle<()>, _>(IngressUowError::EffectIntentConflict)
        })
        .await;
    assert!(matches!(failed, Err(IngressUowError::EffectIntentConflict)));
    assert_eq!(row_count(&db).await, 0);
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_default_command_waits_for_the_writer_as_begin_does() {
    let _guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("command-default-wait").await;
    let held = db.begin().await.expect("hold the writer");
    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        held.rollback().await.expect("release the writer");
    };
    let started = std::time::Instant::now();
    let (value, ()) = tokio::join!(uow.write_command_default(commit_two), release);
    assert_eq!(value.expect("no bound of its own ends the wait"), 7);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the command waited for the holder: {:?}",
        started.elapsed()
    );
    assert_eq!(row_count(&db).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statement_cache_activity_is_exported_by_role_and_result() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let db = Database::from_config("stmt-cache-metrics", &DatabaseConfig::new(":memory:"))
        .await
        .expect("database");
    let tenant = db.tenant_db().clone();
    tenant
        .execute(
            "CREATE TABLE IF NOT EXISTS stmt_cache_metric_probe (k INTEGER PRIMARY KEY, v TEXT)",
            waddle_tenancy::tenant_params![],
        )
        .await
        .expect("create");
    for i in 0..20_i64 {
        tenant
            .execute(
                "INSERT OR REPLACE INTO stmt_cache_metric_probe (k, v) VALUES (?1, 'x')",
                waddle_tenancy::tenant_params![i],
            )
            .await
            .expect("insert");
    }
    let hits = |role: &str, result: &str| {
        guard
            .counter_sum(
                "waddle.db.stmt_cache.prepares",
                &[("role", role), ("result", result)],
            )
            .unwrap_or(0)
    };
    for _ in 0..200 {
        if hits("writer", "hit") >= 17 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(hits("writer", "hit") >= 17, "hits exported");
    assert!(hits("writer", "first_use") >= 1);
    assert!(hits("writer", "fill") >= 1);
    assert!(
        hits("writer", "ineligible") >= 1,
        "the CREATE is uncacheable"
    );
    assert!(
        guard
            .counter_sum("waddle.db.schema.changes", &[])
            .unwrap_or(0)
            >= 1,
        "the CREATE TABLE is a real schema change"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_commands_report_one_batch_and_one_commit() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (_directory, db, uow) = durable_uow("batch-metrics").await;
    let sample = |name: &str| {
        (
            guard.histogram_count(name, &[]).unwrap_or(0),
            guard.histogram_sum(name, &[]).unwrap_or(0.0),
        )
    };
    let commits = || {
        guard
            .counter_sum("waddle.db.writer.commits", &[("outcome", "commit")])
            .unwrap_or(0)
    };
    let (count_before, sum_before) = sample("waddle.db.writer.batch_size");
    let commits_before = commits();

    let gate = db.begin().await.expect("hold the writer");
    let mut handles = Vec::new();
    for id in 1..=3_i64 {
        let uow = uow.clone();
        handles.push(
            queued(async move {
                uow.write_command(COMMAND_WAIT * 5, move |write| {
                    write.test_transaction_mut().execute(
                        "INSERT INTO command_rows (id, note) VALUES (?, 'q')",
                        waddle_server::db_params![id],
                    )?;
                    Ok(Settle::Commit(()))
                })
                .await
            })
            .await,
        );
    }
    gate.rollback().await.expect("release");
    for handle in handles {
        handle.await.expect("join").expect("command");
    }

    for _ in 0..200 {
        let (count, sum) = sample("waddle.db.writer.batch_size");
        if count > count_before {
            assert_eq!(count - count_before, 1, "one batch");
            assert!((sum - sum_before - 3.0).abs() < f64::EPSILON, "{sum}");
            assert_eq!(commits() - commits_before, 1, "one COMMIT");
            assert_eq!(row_count(&db).await, 3);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no batch size sample");
}
