//! Version 2 (`sql/v2/`): the channel catalog is tenant-scoped.
//!
//! `channels` is keyed by `(tenant_id, id)`. Rows written before this version
//! take the empty tenant id, which names the deployment's default tenant
//! (`crate::server::xmpp_channels::CatalogTenant` maps a tenant to its key).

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
