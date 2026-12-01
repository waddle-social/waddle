//! Initial schema migration (version 1), which builds the complete schema.
//!
//! Version 1 (`sql/v1/sqlite.sql`) is the single
//! initial entry of the server's migration catalog ([`MigrationRunner::single`]).
//!
//! [`MigrationRunner::single`]: super::MigrationRunner::single

use thiserror::Error;

use super::Migration;
use crate::db::{DatabaseError, Transaction};

/// Ledger version of the initial schema migration.
pub const INITIAL_SCHEMA_VERSION: i64 = 1;

/// Compatibility alias for [`INITIAL_SCHEMA_VERSION`].
pub const BASELINE_VERSION: i64 = INITIAL_SCHEMA_VERSION;

const INITIAL_SCHEMA_DESCRIPTION: &str = "initial schema v1";

/// Legacy environment variable retained for startup config validation.
pub const BASELINE_ACTION_ENV: &str = "WADDLE_DB_BASELINE_ACTION";

const SQLITE_SQL: &str = include_str!("../../../sql/v1/sqlite.sql");

/// Legacy baseline action setting accepted at startup.
///
/// The migration catalog is now a single `v1` schema with no retired ledger to
/// stamp, so both accepted values simply allow normal migration execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BaselineAction {
    /// Apply pending migrations cleanly.
    #[default]
    Apply,
    /// Accepted for backward-compatible CLI/environment parsing.
    Stamp,
}

/// The value of `WADDLE_DB_BASELINE_ACTION` is not a recognized action.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("WADDLE_DB_BASELINE_ACTION must be unset, 'apply' or 'stamp'")]
pub struct BaselineActionError;

impl BaselineAction {
    /// Parse the variable's value. Unset defaults to [`Self::Apply`]; any
    /// unrecognized value is refused so typos fail fast at startup.
    pub fn parse(value: Option<&str>) -> Result<Self, BaselineActionError> {
        match value {
            None | Some("apply") => Ok(Self::Apply),
            Some("stamp") => Ok(Self::Stamp),
            Some(_) => Err(BaselineActionError),
        }
    }

    /// Read `WADDLE_DB_BASELINE_ACTION`.
    pub fn from_env() -> Result<Self, BaselineActionError> {
        match std::env::var(BASELINE_ACTION_ENV) {
            Ok(value) => Self::parse(Some(&value)),
            Err(std::env::VarError::NotPresent) => Self::parse(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(BaselineActionError),
        }
    }
}

/// Validate `WADDLE_DB_BASELINE_ACTION` if set in the environment.
pub fn select_from_env() -> Result<(), String> {
    let _ = BaselineAction::from_env().map_err(|error| error.to_string())?;
    Ok(())
}

/// The initial v1 schema as a catalog entry.
pub(super) fn migration() -> Migration {
    Migration {
        version: INITIAL_SCHEMA_VERSION,
        description: INITIAL_SCHEMA_DESCRIPTION.to_string(),
        sql_sqlite: SQLITE_SQL,
    }
}

/// Apply the v1 schema SQL in the migration transaction.
pub(super) async fn apply(
    tx: &mut Transaction<'_>,
    migration: &Migration,
) -> Result<(), DatabaseError> {
    tx.execute_batch(migration.sql_sqlite).await
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::db::migrations::migration_checksum;

    #[test]
    fn the_action_defaults_to_apply_and_rejects_unknown_values() {
        assert_eq!(BaselineAction::parse(None), Ok(BaselineAction::Apply));
        assert_eq!(
            BaselineAction::parse(Some("apply")),
            Ok(BaselineAction::Apply)
        );
        assert_eq!(
            BaselineAction::parse(Some("stamp")),
            Ok(BaselineAction::Stamp)
        );
        for value in ["", "Stamp", "apply ", "true"] {
            assert_eq!(BaselineAction::parse(Some(value)), Err(BaselineActionError));
        }
    }

    #[test]
    fn the_v1_entry_is_the_sqlite_schema() {
        let initial = migration();
        assert_eq!(initial.version, INITIAL_SCHEMA_VERSION);
        assert_eq!(initial.version, 1);
        assert_eq!(initial.description, "initial schema v1");
        assert_eq!(
            migration_checksum(&initial),
            hex::encode(Sha256::digest(SQLITE_SQL.as_bytes()))
        );
    }
}
