//! Version 4 (`sql/v4/`): extension grants, extension bot rooms and provider
//! webhook deliveries are keyed by tenant.
//!
//! The `tenant_id` of these rows is the tenant's XMPP domain. Rows written
//! before this version take `'default'`, which startup assigns to the
//! deployment's default tenant
//! (`crate::server::xmpp_channels::adopt_unassigned_channels`).

use super::Migration;

/// Ledger version of the tenant-scoped extension tables.
pub const TENANT_SCOPED_EXTENSIONS_VERSION: i64 = 4;

const DESCRIPTION: &str =
    "tenant-scoped extension grants, extension bot rooms and provider webhook deliveries";

const POSTGRES_SQL: &str = include_str!("../../../sql/v4/postgres.sql");
const SQLITE_SQL: &str = include_str!("../../../sql/v4/sqlite.sql");

pub(super) fn migration() -> Migration {
    Migration {
        version: TENANT_SCOPED_EXTENSIONS_VERSION,
        description: DESCRIPTION.to_string(),
        sql_sqlite: SQLITE_SQL,
        sql_postgres: POSTGRES_SQL,
    }
}
