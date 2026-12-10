//! A transaction whose closure fails is rolled back on purpose; that is not
//! the "connection left in a transaction" invariant breach and must not be
//! logged as one.
//!
//! Its own test binary: the owner thread only sees the process-wide
//! subscriber, which a test binary can install once.

use std::io::Write;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;
use waddle_tenancy::tenant_db::{TenantDb, TenantDbError, TenantDbOptions};
use waddle_tenancy::tenant_params;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_closure_rolls_back_without_the_invariant_warning() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .expect("no other subscriber in this binary");
    let dir = TempDir::new().expect("tempdir");
    let db = TenantDb::open(dir.path().join("rollback.db"), TenantDbOptions::default())
        .await
        .expect("open");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", tenant_params![])
        .await
        .expect("create");

    for _ in 0..3 {
        let failed = db
            .transaction(|tx| {
                tx.execute("INSERT INTO t (id) VALUES (1)", tenant_params![])?;
                Err::<(), _>(TenantDbError::Sql("closure refused".to_owned()))
            })
            .await;
        assert!(failed.is_err());
    }
    let rows = db
        .query("SELECT id FROM t", tenant_params![])
        .await
        .expect("query");
    assert!(rows.is_empty(), "the failed closures were rolled back");

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).expect("utf8");
    assert!(
        !log.contains("left in a transaction"),
        "an intended rollback was logged as an invariant breach:\n{log}"
    );
}
