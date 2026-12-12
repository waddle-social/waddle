//! A failed COMMIT of an ingress writer command is an unknown outcome for the
//! commit that asked for it, and an ordinary database error for the others.
#![cfg(feature = "test-support")]

use std::time::Duration;

use waddle_server::ingress_uow::{IngressUowError, Settle};

use crate::ingress_support::IngressFixture;
use crate::writer_queue::queued;

/// A command that succeeds; the writer's COMMIT that follows is the part that
/// the fault injected by each test makes fail.
fn succeed(
    write: &mut waddle_server::ingress_uow::IngressWrite<'_, '_, '_>,
) -> Result<Settle<()>, IngressUowError> {
    write
        .test_transaction_mut()
        .execute("SELECT 1 WHERE 0", ())
        .map_err(IngressUowError::from)?;
    Ok(Settle::Commit(()))
}

#[tokio::test]
async fn failed_commit_is_ambiguous_for_the_ingress_commit() {
    let fixture = IngressFixture::sqlite().await;
    fixture.db.inject_fail_next_batch_commit();
    let result = fixture
        .uow
        .write_command_unknown_outcome(Duration::from_millis(100), succeed)
        .await;
    assert!(
        matches!(result, Err(IngressUowError::AmbiguousCommit)),
        "{result:?}"
    );
    fixture.close().await;
}

#[tokio::test]
async fn failed_commit_is_a_database_error_for_other_commands() {
    let fixture = IngressFixture::sqlite().await;
    fixture.db.inject_fail_next_batch_commit();
    let result = fixture
        .uow
        .write_command(Duration::from_millis(100), succeed)
        .await;
    assert!(
        matches!(result, Err(IngressUowError::Database { .. })),
        "{result:?}"
    );
    fixture.close().await;
}

#[tokio::test]
async fn failure_of_the_commands_own_statement_is_not_ambiguous() {
    let fixture = IngressFixture::sqlite().await;
    let result = fixture
        .uow
        .write_command_unknown_outcome(Duration::from_millis(100), |write| {
            write
                .test_transaction_mut()
                .execute("INSERT INTO no_such_table VALUES (1)", ())
                .map_err(IngressUowError::from)?;
            Ok(Settle::Commit(()))
        })
        .await;
    assert!(
        matches!(result, Err(IngressUowError::Database { .. })),
        "{result:?}"
    );
    fixture.close().await;
}

/// These tests need one transaction. The normal 10 ms admission budget can
/// split already queued commands on a busy runner. Keep the command deadlines
/// and batch size cap, and remove only the elapsed-time cutoff for this owner.
async fn batch_fixture(directory: &tempfile::TempDir) -> IngressFixture {
    use waddle_server::config::LineageConfig;
    use waddle_server::db::{lineage, Database};
    use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
    use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

    let path = directory.path().join("ingress.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("tenant baseline");
    let options = TenantDbOptions::default()
        .with_expected_schema_version(TENANT_SCHEMA_VERSION)
        .with_group_commit_budget(Duration::MAX);
    let tenant = TenantDb::open(&path, options)
        .await
        .expect("batch database");
    let db = Database::from_tenant_db("ingress-test", tenant);
    let lineage = LineageConfig {
        deployment_uuid: Some(lineage::DeploymentUuid(uuid::Uuid::new_v4())),
        action: None,
    };
    lineage::enroll(&db, &lineage)
        .await
        .expect("enroll lineage");
    IngressFixture::existing(db, lineage).await
}

/// Commands queued behind a held writer share one transaction. When its
/// COMMIT fails, each command that had succeeded gets the failure its own
/// entry point reports (ambiguous for the ingress commit, a database error
/// for the others), and a command that failed on its own keeps its error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_batch_commit_reaches_every_member_by_its_own_mapping() {
    let directory = tempfile::tempdir().expect("batch fixture directory");
    let fixture = batch_fixture(&directory).await;
    let gate = fixture.db.begin().await.expect("hold the writer");

    let queue = |uow: waddle_server::ingress_uow::IngressUnitOfWork, kind: u8| {
        queued(async move {
            let bound = Duration::from_secs(5);
            match kind {
                0 => uow.write_command_unknown_outcome(bound, succeed).await,
                1 => uow.write_command(bound, succeed).await,
                _ => {
                    uow.write_command_unknown_outcome(bound, |write| {
                        write
                            .test_transaction_mut()
                            .execute("INSERT INTO no_such_table VALUES (1)", ())
                            .map_err(IngressUowError::from)?;
                        Ok(Settle::Commit(()))
                    })
                    .await
                }
            }
        })
    };
    let mut handles = Vec::new();
    for kind in [0, 1, 2, 0] {
        handles.push(queue(fixture.uow.clone(), kind).await);
    }
    fixture.db.inject_fail_next_batch_commit();
    gate.rollback().await.expect("release the writer");

    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("join"));
    }
    assert!(
        matches!(results[0], Err(IngressUowError::AmbiguousCommit)),
        "{:?}",
        results[0]
    );
    assert!(
        matches!(results[1], Err(IngressUowError::Database { .. })),
        "{:?}",
        results[1]
    );
    assert!(
        matches!(results[2], Err(IngressUowError::Database { .. })),
        "a member that failed on its own is not ambiguous: {:?}",
        results[2]
    );
    assert!(
        matches!(results[3], Err(IngressUowError::AmbiguousCommit)),
        "{:?}",
        results[3]
    );
    fixture.close().await;
}

/// An engine error in a later member rolls back the shared transaction. The
/// member that had already asked to commit is told that nothing committed and
/// the command may be retried: that is a retryable database error, not an
/// ambiguous commit. The member that hit the error keeps its own error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_rolled_back_by_a_later_member_is_not_ambiguous() {
    let directory = tempfile::tempdir().expect("batch fixture directory");
    let fixture = batch_fixture(&directory).await;
    let gate = fixture.db.begin().await.expect("hold the writer");
    let bound = Duration::from_secs(5);

    let first_uow = fixture.uow.clone();
    let first = queued(async move {
        first_uow
            .write_command_unknown_outcome(bound, succeed)
            .await
    })
    .await;
    let offender_uow = fixture.uow.clone();
    let offender = queued(async move {
        offender_uow
            .write_command_unknown_outcome(bound, |write| {
                // A runtime error, not a constraint: the engine rolls back
                // the whole transaction.
                write
                    .test_transaction_mut()
                    .execute("SELECT json('{bad')", ())
                    .map_err(IngressUowError::from)?;
                Ok(Settle::Commit(()))
            })
            .await
    })
    .await;
    gate.rollback().await.expect("release the writer");

    let first = first.await.expect("join");
    assert!(
        matches!(&first, Err(error) if error.retry_class().is_retryable()),
        "nothing committed, so the member may retry: {first:?}"
    );
    assert!(!matches!(first, Err(IngressUowError::AmbiguousCommit)));
    assert!(offender.await.expect("join").is_err());
    // The writer serves the next command normally.
    fixture
        .uow
        .write_command_unknown_outcome(bound, succeed)
        .await
        .expect("healthy");
    fixture.close().await;
}
