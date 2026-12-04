//! Why a migration did not complete.

use std::path::PathBuf;

/// Why `migrate-control-db` stopped.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    /// The arguments are incomplete or invalid. Nothing was read or written.
    #[error("{0}")]
    Usage(String),
    /// The control database cannot be migrated as it is.
    #[error("{0}")]
    Refused(String),
    #[error("control database: {0}")]
    Source(#[from] turso::Error),
    #[error("tenant database: {0}")]
    Destination(#[from] waddle_tenancy::TenantDbError),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Rows could not be placed in a tenant.
    #[error("{0}")]
    Unattributed(String),
    /// A destination table does not hold what was copied into it.
    #[error("row counts differ: {0}")]
    CountMismatch(String),
    #[error("{0}")]
    Internal(String),
}

impl MigrateError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
