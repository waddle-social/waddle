//! Database module for Waddle Server.
//!
//! Core infrastructure now uses SQLx adapters and a single logical database.

pub mod actor;
mod backend;
pub mod blocking;
pub mod bootstrap;
pub mod entity_caps;
pub(crate) mod last_activity;
pub mod lineage;
pub mod local_space_subscriptions;
mod mam_executor;
mod mam_storage;
mod migrations;
pub mod placement_fence;
mod pool;
pub(crate) mod private_xml;
pub mod roster;
pub mod s2s_accounts;
pub mod s2s_spaces;
mod schema;
pub mod tenant_registry;
pub mod turso_tenant_store;
mod value;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePool;
#[cfg(test)]
use std::path::Path;
use std::str::FromStr;
use thiserror::Error;
use tracing::{debug, info, instrument};

pub use backend::MAIN_POOL_ACQUIRE_TIMEOUT;
use backend::{connect_backend, DatabaseBackend};
pub use backend::{ConnectionGuard, DatabaseDriver, Transaction};
pub use mam_storage::DatabaseMamStorage;
pub use migrations::{migration_checksum, Migration, MigrationLedgerError, MigrationRunner};
pub use migrations::{
    select_schema_baseline_from_env, BaselineAction, BaselineActionError, BASELINE_ACTION_ENV,
    BASELINE_VERSION, INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION,
    TENANT_SCOPED_EXTENSIONS_VERSION, TENANT_SCOPED_TUPLES_VERSION,
};
pub use pool::{DatabasePool, PoolConfig, PoolHealth};
pub use schema::{i64_sql_type, null_safe_eq};
pub use value::{row_value, DbDecode, IntoParams, Row, Rows, Value, ValueExt};

#[macro_export]
macro_rules! db_params {
    () => {
        Vec::<$crate::db::Value>::new()
    };
    ($($value:expr),+ $(,)?) => {
        vec![$($crate::db::Value::from($value)),+]
    };
}

#[cfg(test)]
mod cancelled_begin_tests;

#[cfg(test)]
mod tenant_backend_tests;

#[cfg(test)]
mod tests;

mod database;
pub(crate) use database::sqlite_url_is_in_memory;
use database::sqlite_url_query_requests_memory;
pub use database::Database;
pub use database::DatabaseConfig;
pub use database::DatabaseError;
pub use database::DatabaseErrorKind;
pub(crate) use database::SqlitePoolStorage;
pub use database::DEFAULT_POOL_SIZE;
