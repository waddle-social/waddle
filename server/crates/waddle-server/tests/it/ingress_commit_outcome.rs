//! A failed COMMIT of an ingress writer command is an unknown outcome for the
//! commit that asked for it, and an ordinary database error for the others.
#![cfg(feature = "test-support")]

use std::time::Duration;

use waddle_server::ingress_uow::{IngressUowError, Settle};

use crate::ingress_support::IngressFixture;

/// Ends the transaction itself, so the writer's COMMIT that follows the
/// command fails with "no transaction is active".
fn end_transaction_early(
    write: &mut waddle_server::ingress_uow::IngressWrite<'_, '_, '_>,
) -> Result<Settle<()>, IngressUowError> {
    write
        .test_transaction_mut()
        .execute("COMMIT", ())
        .map_err(IngressUowError::from)?;
    Ok(Settle::Commit(()))
}

#[tokio::test]
async fn failed_commit_is_ambiguous_for_the_ingress_commit() {
    let fixture = IngressFixture::sqlite().await;
    let result = fixture
        .uow
        .write_command_unknown_outcome(Duration::from_millis(100), end_transaction_early)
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
    let result = fixture
        .uow
        .write_command(Duration::from_millis(100), end_transaction_early)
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
