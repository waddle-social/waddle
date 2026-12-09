//! Core database runtime, lineage attestation, and typed ingress entry for Waddle Server.
//!
//! Core infrastructure runs on per-tenant Turso databases (ADR-0022).

pub mod actor;
mod backend;
pub mod blocking;
pub mod bootstrap;
pub mod entity_caps;
pub mod ingress_epoch;
pub mod ingress_retry;
pub mod last_activity;
pub mod lineage;
mod mam_executor;
pub mod mam_storage;
pub mod pool;
pub mod private_xml;
pub mod pubsub_items;
pub mod retirement;
pub mod roster;
pub mod s2s_accounts;
pub mod schema;
pub mod settled;
pub mod telemetry;
pub mod time;
pub mod typed_entry;

pub use backend::{ConnectionGuard, Transaction, WriteTransaction};
pub use mam_storage::DatabaseMamStorage;
pub use pool::{DatabasePool, PoolHealth};
pub use schema::{i64_sql_type, null_safe_eq};
pub use value::{row_value, DbDecode, IntoParams, Row, Rows, Value, ValueExt};
pub use waddle_tenancy::TxSite;

#[macro_export]
macro_rules! db_params {
    () => {
        Vec::<$crate::Value>::new()
    };
    ($($value:expr),+ $(,)?) => {
        vec![$($crate::Value::from($value)),+]
    };
}

#[cfg(test)]
mod cancelled_begin_tests;
#[cfg(test)]
mod write_tests;
#[cfg(test)]
mod writer_metrics_tests;

#[cfg(test)]
mod tenant_backend_tests;

#[cfg(test)]
mod tests;

mod database;
mod scratch;
mod value;

pub use database::{
    sqlite_url_is_in_memory, Database, DatabaseConfig, DatabaseError, DatabaseErrorKind,
};
