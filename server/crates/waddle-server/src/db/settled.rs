//! Writer commands that decide how their transaction ends.
//!
//! A command passed to [`write_settled`] runs as one synchronous closure on
//! the tenant's writer thread, like [`Database::write`]. It returns
//! [`Settle::Commit`] to commit, [`Settle::Rollback`] to roll back and still
//! hand its value to the caller, or an error, which rolls back too.

use std::future::Future;

use waddle_db::{Database, DatabaseError, TxSite, WriteTransaction};

/// How a command ends its transaction.
pub(crate) enum Settle<T> {
    Commit(T),
    Rollback(T),
}

/// Why `write_at` did not return a committed value.
enum Unsettled<T, E> {
    Rollback(T),
    Failed(E),
    Database(DatabaseError),
}

impl<T, E> From<DatabaseError> for Unsettled<T, E> {
    fn from(error: DatabaseError) -> Self {
        Self::Database(error)
    }
}

/// Run `command` as one write transaction. A failure to begin, commit or run
/// the transaction converts through `E: From<DatabaseError>`; the command's
/// own errors pass through unchanged.
///
/// Not an `async fn`: the transaction is reported at the caller's site
/// (`#[track_caller]`).
#[track_caller]
pub(crate) fn write_settled<T, E, F>(
    db: &Database,
    command: F,
) -> impl Future<Output = Result<T, E>> + '_
where
    T: Send + 'static,
    E: From<DatabaseError> + Send + 'static,
    F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<Settle<T>, E> + Send + 'static,
{
    let site = TxSite::caller();
    async move {
        let settled = db
            .write_at(site, move |tx| match command(tx) {
                Ok(Settle::Commit(value)) => Ok(value),
                Ok(Settle::Rollback(value)) => Err(Unsettled::Rollback(value)),
                Err(error) => Err(Unsettled::Failed(error)),
            })
            .await;
        match settled {
            Ok(value) | Err(Unsettled::Rollback(value)) => Ok(value),
            Err(Unsettled::Failed(error)) => Err(error),
            Err(Unsettled::Database(error)) => Err(E::from(error)),
        }
    }
}
