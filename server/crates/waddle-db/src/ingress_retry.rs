//! Driver retry/timeout classification and shared send-attempt clock SQL.

use std::fmt;

use crate::{DatabaseError, DatabaseErrorKind};

/// Sanitized driver error classification retained after database diagnostics are
/// discarded at the ingress boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbRetryClass {
    /// A known Foundation parent acquisition refused to wait (55P03).
    CanonicalLockContention,
    SerializationFailure,
    Deadlock,
    SqliteContention,
    NotRetryable,
}

impl DbRetryClass {
    pub fn from_database_error(error: &DatabaseError) -> Self {
        match error {
            // A tenant database reports lock contention and snapshot conflicts
            // as typed errors; both are re-runnable like SQLite BUSY/LOCKED.
            DatabaseError::Tenant(error) if error.is_retryable() => Self::SqliteContention,
            _ => Self::NotRetryable,
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::SerializationFailure
                | Self::Deadlock
                | Self::SqliteContention
                | Self::CanonicalLockContention
        )
    }
}

/// Operator diagnostic retained from a database failure that ingress otherwise
/// reduces to a [`DbRetryClass`]: the driver-independent kind and the engine's
/// own message, bounded in length.
///
/// The engines behind ingress storage (SQLite and per-tenant Turso) name
/// tables, columns and unsupported syntax in their messages and never echo
/// bound parameter values, so the text is safe for logs. It exists so that a
/// failure that retries forever can be diagnosed from the log line alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseCause {
    kind: DatabaseErrorKind,
    detail: String,
}

impl DatabaseCause {
    /// Longest engine message kept, in bytes of UTF-8 (cut on a character
    /// boundary).
    const MAX_DETAIL_BYTES: usize = 240;

    pub fn from_database_error(error: &DatabaseError) -> Self {
        let mut detail = error.to_string();
        if detail.len() > Self::MAX_DETAIL_BYTES {
            let mut end = Self::MAX_DETAIL_BYTES;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            detail.push_str("...");
        }
        Self {
            kind: error.kind(),
            detail,
        }
    }

    pub fn kind(&self) -> DatabaseErrorKind {
        self.kind
    }
}

impl fmt::Display for DatabaseCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?} database error: {}", self.kind, self.detail)
    }
}

impl std::error::Error for DatabaseCause {}

/// Recognize only driver timeout evidence, before diagnostics are discarded.
pub fn is_database_timeout(error: &DatabaseError) -> bool {
    matches!(
        error,
        DatabaseError::Tenant(waddle_tenancy::TenantDbError::TransactionTimedOut)
    )
}

/// SQL shared by custody and fanout boundaries. Completion never expires;
/// either in-flight phase excludes competing sinks only until its deadline.
pub fn send_attempt_blocks_delivery() -> String {
    let clock = database_clock();
    format!("(state = 2 OR expires_at_ms > {clock})")
}

pub fn database_clock() -> &'static str {
    "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_busy_and_conflict_are_retryable() {
        use waddle_tenancy::TenantDbError as T;
        for (error, expected) in [
            (T::Busy("locked".into()), DbRetryClass::SqliteContention),
            (
                T::Conflict("snapshot".into()),
                DbRetryClass::SqliteContention,
            ),
            (T::BatchRolledBack, DbRetryClass::SqliteContention),
            (T::CommitOutcomeUnknown, DbRetryClass::NotRetryable),
            (T::Constraint("unique".into()), DbRetryClass::NotRetryable),
            (T::Sql("syntax".into()), DbRetryClass::NotRetryable),
        ] {
            assert_eq!(
                DbRetryClass::from_database_error(&DatabaseError::Tenant(error)),
                expected
            );
        }
    }
}
