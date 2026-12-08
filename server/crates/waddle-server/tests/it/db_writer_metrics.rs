//! The tenant database writer histograms (#3312) carry the real outer caller
//! of an ingress transaction, not the `ingress_uow` wrapper that began it.

use std::time::Duration;

use waddle_server::config::LineageConfig;
use waddle_server::db::{lineage, Database, DatabaseConfig};
use waddle_server::ingress_uow::IngressUnitOfWork;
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
    let lineage_config = LineageConfig {
        deployment_uuid: Some(lineage::DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    lineage::enroll(&db, &lineage_config)
        .await
        .expect("lineage");
    let uow = IngressUnitOfWork::open(db, lineage_config).expect("uow");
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
