//! Database module for Waddle Server.
//!
//! Core infrastructure runs on per-tenant Turso databases (ADR-0022).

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
pub mod placement_fence;
mod pool;
pub(crate) mod private_xml;
pub mod roster;
pub mod s2s_accounts;
pub mod s2s_spaces;
mod schema;
mod value;

use thiserror::Error;
use tracing::{debug, info, instrument};

pub use backend::{ConnectionGuard, DatabaseDriver, Transaction};
pub use mam_storage::DatabaseMamStorage;
pub use pool::{DatabasePool, PoolHealth};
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
pub use database::Database;
pub use database::DatabaseConfig;
pub use database::DatabaseError;
pub use database::DatabaseErrorKind;
