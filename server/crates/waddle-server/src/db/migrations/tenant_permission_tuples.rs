//! Version 2: tenant-scoped permission tuples (`sql/v2/`).
//!
//! The local permission backend keeps every tenant's tuples in
//! `permission_tuples`; this migration adds the `tenant_id` column each
//! tuple is scoped by and makes a tuple unique per tenant.

use super::Migration;

/// Ledger version of the tenant-scoped permission tuples migration.
pub const TENANT_PERMISSION_TUPLES_VERSION: i64 = 2;

const DESCRIPTION: &str = "tenant-scoped permission tuples";

const POSTGRES_SQL: &str = include_str!("../../../sql/v2/postgres.sql");
const SQLITE_SQL: &str = include_str!("../../../sql/v2/sqlite.sql");

/// The migration as a catalog entry.
pub(super) fn migration() -> Migration {
    Migration {
        version: TENANT_PERMISSION_TUPLES_VERSION,
        description: DESCRIPTION.to_owned(),
        sql_sqlite: SQLITE_SQL,
        sql_postgres: POSTGRES_SQL,
    }
}
