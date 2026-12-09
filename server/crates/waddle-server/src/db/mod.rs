//! Database module for Waddle Server (re-exported from `waddle_db`).
//!
//! Core infrastructure runs on per-tenant Turso databases (ADR-0022).

pub use waddle_permissions::{local_space_subscriptions, s2s_spaces};

pub use waddle_db::{
    actor, blocking, bootstrap, entity_caps, i64_sql_type, lineage, mam_storage, null_safe_eq,
    roster, row_value, s2s_accounts, ConnectionGuard, Database, DatabaseConfig, DatabaseError,
    DatabaseErrorKind, DatabaseMamStorage, DatabasePool, IntoParams, PoolHealth, Row, Rows,
    Transaction, Value, ValueExt, WriteTransaction,
};
pub(crate) use waddle_db::{last_activity, private_xml};

mod settled;
pub(crate) use settled::{write_settled, Settle};
