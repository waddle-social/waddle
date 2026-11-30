//! Version 3 (`sql/v3/`): permission tuples, Space metadata and avatar state
//! are keyed by tenant.
//!
//! `permission_tuples.tenant_id` is the tenant's XMPP domain. Tuples the
//! migration cannot place take `'default'`, which startup assigns to the
//! deployment's default tenant
//! (`crate::server::xmpp_channels::adopt_unassigned_channels`).

use super::Migration;

/// Ledger version of the tenant-scoped permission tuples.
pub const TENANT_SCOPED_TUPLES_VERSION: i64 = 3;

const DESCRIPTION: &str = "tenant-scoped permission tuples, space metadata and avatar state";

const POSTGRES_SQL: &str = include_str!("../../../sql/v3/postgres.sql");
const SQLITE_SQL: &str = include_str!("../../../sql/v3/sqlite.sql");

pub(super) fn migration() -> Migration {
    Migration {
        version: TENANT_SCOPED_TUPLES_VERSION,
        description: DESCRIPTION.to_string(),
        sql_sqlite: SQLITE_SQL,
        sql_postgres: POSTGRES_SQL,
    }
}
