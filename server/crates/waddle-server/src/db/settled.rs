//! Writer commands that decide how their transaction ends.
//!
//! [`write_settled`] is [`waddle_db::settled::write_settled`] for errors that
//! convert from a [`DatabaseError`].

use std::future::Future;

use waddle_db::{Database, DatabaseError, WriteTransaction};

pub(crate) use waddle_db::settled::Settle;

/// Run `command` as one write transaction. A failure to begin, commit or run
/// the transaction converts through `E: From<DatabaseError>`; the command's
/// own errors pass through unchanged.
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
    waddle_db::settled::write_settled(db, E::from, command)
}
