//! Writer-thread commands for waddle-sm's storage.
//!
//! A command is a synchronous closure run by [`Database::write_at`] on the
//! tenant's owner thread between `BEGIN IMMEDIATE` and `COMMIT`, so the
//! writer is never held across an await. The closure settles the
//! transaction: [`Settle::Commit`] commits, [`Settle::Rollback`] rolls back
//! and still hands its value to the caller, and an error rolls back too.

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

/// Run `command` as one write transaction. A failure to begin, commit or
/// run the transaction is mapped by `map_database`; the command's own errors
/// pass through unchanged.
///
/// Not an `async fn`: the transaction is reported at the call site of the
/// caller (`#[track_caller]`).
#[track_caller]
pub(crate) fn write_settled<T, E, F>(
    db: &Database,
    map_database: fn(DatabaseError) -> E,
    command: F,
) -> impl Future<Output = Result<T, E>> + '_
where
    T: Send + 'static,
    E: Send + 'static,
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
            Err(Unsettled::Database(error)) => Err(map_database(error)),
        }
    }
}

/// [`write_settled`] for a command that commits whenever it succeeds.
#[track_caller]
pub(crate) fn write_committed<T, E, F>(
    db: &Database,
    map_database: fn(DatabaseError) -> E,
    command: F,
) -> impl Future<Output = Result<T, E>> + '_
where
    T: Send + 'static,
    E: Send + 'static,
    F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, E> + Send + 'static,
{
    write_settled(db, map_database, move |tx| command(tx).map(Settle::Commit))
}
