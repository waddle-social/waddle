//! Database migration system for Waddle Server.
//!
//! The migration catalog starts at version 1 (`initial schema v1`, embedded
//! from `sql/v1/`); later versions follow it (`sql/v2/`). The ledger table
//! `_migrations` records each applied version with its checksum.

mod baseline;
mod checksum;
mod ledger_error;
mod owner;
mod postgres_ledger;
mod runner;
mod sql;
mod tenant_scoped_channels;
mod tenant_scoped_extensions;
mod tenant_scoped_tuples;
#[cfg(test)]
mod tests;
mod types;

pub(crate) use baseline::postgres_function_body;
pub use baseline::{
    select_from_env as select_schema_baseline_from_env, BaselineAction, BaselineActionError,
    BASELINE_ACTION_ENV, BASELINE_VERSION, INITIAL_SCHEMA_VERSION,
};
pub use checksum::migration_checksum;
pub use ledger_error::MigrationLedgerError;
pub(crate) use owner::is_installed_epoch_guard_body;
pub(crate) use owner::verify_relation_guard_candidate_in_transaction;
pub(crate) use owner::verify_room_observation_migration_v1023_in_transaction;
pub use owner::{
    acquire_dark_shared_migration_ledger_v1023, acquire_dark_shared_migration_ledger_v1030_read,
    acquire_dark_shared_migration_ledger_v1030_write, bootstrap_dark_postgres_mam_owner,
    grant_dark_owner_rejection_runtime_access, inspect_dark_owner_rejection_runtime_access,
    inspect_dark_postgres_epoch_acl, run_dark_postgres_owner,
    verify_dark_shared_migration_ledger_v1030_read_sqlx, DarkEpochAclStage,
    DarkLedgerPreflightError, DarkMamOwnerError, DarkMigrationLedgerPins, DarkMigrationOwnerConfig,
    DarkMigrationOwnerError, OwnerRejectionGrantError, OwnerRejectionGrantState,
    SharedMigrationLedger,
};
#[cfg(feature = "test-support")]
pub use owner::{
    observe_disposable_epoch_transition_lab, run_disposable_epoch_transition_lab,
    DisposableEpochTransitionAttempt, DisposableEpochTransitionConfig,
    DisposableEpochTransitionError, DisposableEpochTransitionFault,
    DisposableEpochTransitionObservation,
};
pub(crate) use owner::{
    verify_dark_shared_migration_ledger_v1030_partial_profile_sqlx,
    verify_dark_shared_migration_ledger_v1030_write_sqlx,
};
pub use runner::MigrationRunner;
pub(crate) use runner::MIGRATION_LEDGER_ADVISORY_LOCK_KEY;
pub use tenant_scoped_channels::TENANT_SCOPED_CHANNELS_VERSION;
pub use tenant_scoped_extensions::TENANT_SCOPED_EXTENSIONS_VERSION;
pub use tenant_scoped_tuples::TENANT_SCOPED_TUPLES_VERSION;
pub use types::Migration;
