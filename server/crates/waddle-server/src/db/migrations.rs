//! Database migration system for Waddle Server.
//!
//! The migration catalog starts at version 1 (`initial schema v1`, embedded
//! from `sql/v1/`); later versions follow it (`sql/v2/`). The ledger table
//! `_migrations` records each applied version with its checksum.

mod baseline;
mod checksum;
mod ledger_error;
mod runner;
mod sql;
mod tenant_scoped_channels;
mod tenant_scoped_extensions;
mod tenant_scoped_tuples;
#[cfg(test)]
mod tests;
mod types;

pub use baseline::{
    select_from_env as select_schema_baseline_from_env, BaselineAction, BaselineActionError,
    BASELINE_ACTION_ENV, BASELINE_VERSION, INITIAL_SCHEMA_VERSION,
};
pub use checksum::migration_checksum;
pub use ledger_error::MigrationLedgerError;
pub use runner::MigrationRunner;
pub use tenant_scoped_channels::TENANT_SCOPED_CHANNELS_VERSION;
pub use tenant_scoped_extensions::TENANT_SCOPED_EXTENSIONS_VERSION;
pub use tenant_scoped_tuples::TENANT_SCOPED_TUPLES_VERSION;
pub use types::Migration;
