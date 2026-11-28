//! Version 2 (`sql/v2/`): the channel catalog is tenant-scoped.
//!
//! `channels` is keyed by `(tenant_id, id)`, `tenant_id` being the tenant's
//! XMPP domain (`crate::server::tenant_scope::TenantKey`). Rows written before
//! this version take `'default'`, which startup assigns to the deployment's
//! default tenant (`crate::server::xmpp_channels::adopt_unassigned_channels`).

use super::Migration;

/// Ledger version of the tenant-scoped channel catalog.
pub const TENANT_SCOPED_CHANNELS_VERSION: i64 = 2;

const DESCRIPTION: &str = "tenant-scoped channel catalog";

const POSTGRES_SQL: &str = include_str!("../../../sql/v2/postgres.sql");
const SQLITE_SQL: &str = include_str!("../../../sql/v2/sqlite.sql");

pub(super) fn migration() -> Migration {
    Migration {
        version: TENANT_SCOPED_CHANNELS_VERSION,
        description: DESCRIPTION.to_string(),
        sql_sqlite: SQLITE_SQL,
        sql_postgres: POSTGRES_SQL,
    }
}
