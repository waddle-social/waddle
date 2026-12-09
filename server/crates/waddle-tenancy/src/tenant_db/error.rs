//! Typed errors for the tenant database actor. No turso types leak.

use std::path::PathBuf;

use thiserror::Error;

/// Failure of a tenant database operation.
#[derive(Debug, Error)]
pub enum TenantDbError {
    /// The database stayed locked by another connection or process after the
    /// bounded retry.
    #[error("tenant database busy: {0}")]
    Busy(String),
    /// A snapshot or write-write conflict; the caller may re-run the work.
    #[error("tenant database conflict: {0}")]
    Conflict(String),
    /// A constraint (unique, foreign key, check, trigger abort) rejected the write.
    #[error("constraint violation: {0}")]
    Constraint(String),
    /// Any other SQL or engine error.
    #[error("sql error: {0}")]
    Sql(String),
    /// A filesystem error (open, template copy).
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    /// The owner thread has stopped (closed or crashed).
    #[error("tenant database actor is closed")]
    Closed,
    /// The open-database limit was reached.
    #[error("too many open tenant databases (max {max})")]
    TooManyOpen { max: usize },
    /// The transaction closure panicked; the transaction was rolled back.
    #[error("transaction closure panicked: {0}")]
    Panicked(String),
    /// The connection could not be returned to autocommit; the actor refuses
    /// further work until reopened.
    #[error("tenant database connection is poisoned: {0}")]
    Poisoned(String),
    /// `schema_version` is missing or differs from the expected version.
    #[error("schema version mismatch for {path}: expected {expected}, found {found:?}")]
    SchemaVersion {
        path: PathBuf,
        expected: i64,
        found: Option<i64>,
    },
    /// The closure committed or rolled back the transaction itself.
    #[error("transaction ended inside the closure")]
    TransactionEnded,
    /// The interactive transaction sat idle past the tenant's idle timeout and
    /// was rolled back. Nothing it wrote is durable.
    #[error("transaction timed out and was rolled back")]
    TransactionTimedOut,
    /// A statement future of this transaction was cancelled, so its state is
    /// unknown; the transaction was rolled back.
    #[error("transaction cancelled mid-statement and rolled back")]
    TransactionCancelled,
    /// The caller's task already holds a write transaction on this tenant;
    /// waiting for the writer would deadlock on itself.
    #[error("re-entrant transaction: this task already holds a write transaction on this tenant")]
    ReentrantTransaction,
    /// `COMMIT` was sent but its outcome was never reported (the owner thread
    /// died or lost the reply). The data may or may not be durable.
    #[error("commit outcome unknown: the commit was sent but no reply arrived")]
    CommitOutcomeUnknown,
    /// A member of a group commit was rolled back with the whole batch before
    /// its `COMMIT`, because another member's statement made the engine abort
    /// the shared transaction. Nothing of this command is durable and it never
    /// failed on its own: running it again is safe.
    #[error("the write batch was rolled back before its commit; the command can be retried")]
    BatchRolledBack,
    /// A column read as the wrong type or out of range.
    #[error("row access: {0}")]
    RowAccess(String),
}

impl TenantDbError {
    /// True for errors where re-running the whole unit of work may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Busy(_) | Self::Conflict(_) | Self::BatchRolledBack
        )
    }

    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn from_turso(err: &turso::Error) -> Self {
        let msg = err.to_string();
        match err {
            turso::Error::Busy(_) => Self::Busy(msg),
            turso::Error::BusySnapshot(_) => Self::Conflict(msg),
            turso::Error::Constraint(_) => Self::Constraint(msg),
            turso::Error::BatchStatementFailed { error, .. } => Self::from_turso(error),
            _ => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("snapshot") || lower.contains("conflict") {
                    Self::Conflict(msg)
                } else if lower.contains("database is locked") || lower.contains("busy") {
                    Self::Busy(msg)
                } else if lower.contains("constraint") || lower.contains("raise(abort") {
                    Self::Constraint(msg)
                } else {
                    Self::Sql(msg)
                }
            }
        }
    }
}

/// A copy for each member of a failed group commit. [`std::io::Error`] is not
/// `Clone`, so an `Io` error is rebuilt from its kind and text.
impl Clone for TenantDbError {
    fn clone(&self) -> Self {
        match self {
            Self::Busy(m) => Self::Busy(m.clone()),
            Self::Conflict(m) => Self::Conflict(m.clone()),
            Self::Constraint(m) => Self::Constraint(m.clone()),
            Self::Sql(m) => Self::Sql(m.clone()),
            Self::Io { context, source } => Self::Io {
                context: context.clone(),
                source: std::io::Error::new(source.kind(), source.to_string()),
            },
            Self::Closed => Self::Closed,
            Self::TooManyOpen { max } => Self::TooManyOpen { max: *max },
            Self::Panicked(m) => Self::Panicked(m.clone()),
            Self::Poisoned(m) => Self::Poisoned(m.clone()),
            Self::SchemaVersion {
                path,
                expected,
                found,
            } => Self::SchemaVersion {
                path: path.clone(),
                expected: *expected,
                found: *found,
            },
            Self::TransactionEnded => Self::TransactionEnded,
            Self::TransactionTimedOut => Self::TransactionTimedOut,
            Self::TransactionCancelled => Self::TransactionCancelled,
            Self::ReentrantTransaction => Self::ReentrantTransaction,
            Self::CommitOutcomeUnknown => Self::CommitOutcomeUnknown,
            Self::BatchRolledBack => Self::BatchRolledBack,
            Self::RowAccess(m) => Self::RowAccess(m.clone()),
        }
    }
}
