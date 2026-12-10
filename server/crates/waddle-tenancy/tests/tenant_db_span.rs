//! Jobs on the tenant database's owner thread run in the caller's span.
//!
//! Its own test binary: the owner thread only sees the process-wide
//! subscriber, which a test binary can install once.

use tempfile::TempDir;
use tracing::Instrument;
use waddle_tenancy::tenant_db::{TenantDb, TenantDbError, TenantDbOptions};
use waddle_tenancy::tenant_params;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_runs_in_the_span_of_the_task_that_asked_for_it() {
    tracing::subscriber::set_global_default(tracing_subscriber::registry())
        .expect("no other subscriber in this binary");
    let dir = TempDir::new().expect("tempdir");
    let db = TenantDb::open(dir.path().join("span.db"), TenantDbOptions::default())
        .await
        .expect("open");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", tenant_params![])
        .await
        .expect("create");

    let request = tracing::info_span!("request");
    let expected = request.id().expect("the span is enabled");
    let seen = db
        .transaction(|tx| {
            tx.execute("INSERT INTO t (id) VALUES (1)", tenant_params![])?;
            Ok::<_, TenantDbError>(tracing::Span::current().id())
        })
        .instrument(request)
        .await
        .expect("transaction");
    assert_eq!(seen, Some(expected));

    let outside = db
        .transaction(|_| Ok::<_, TenantDbError>(tracing::Span::current().id()))
        .await
        .expect("transaction");
    assert_eq!(outside, None, "the owner thread keeps no span between jobs");
}
