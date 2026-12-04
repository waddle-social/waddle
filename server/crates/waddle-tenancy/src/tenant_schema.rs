//! The consolidated per-tenant baseline schema (ADR-0022).
//!
//! [`TENANT_BASELINE_SQL`] holds the final shape of every tenant-local table as
//! plain `CREATE` statements. Feed it to
//! [`build_template`](crate::tenant_db::build_template) with
//! [`TENANT_SCHEMA_VERSION`] once, provision each tenant database as a copy of
//! the template, and open tenants with
//! `TenantDbOptions::with_expected_schema_version(TENANT_SCHEMA_VERSION)`.
//!
//! Any change to `sql/tenant_baseline.sql` must bump [`TENANT_SCHEMA_VERSION`].

/// DDL, indexes, triggers and singleton seed rows of a tenant database.
pub const TENANT_BASELINE_SQL: &str = include_str!("../sql/tenant_baseline.sql");

/// Version stamped into a template's `schema_version` row.
pub const TENANT_SCHEMA_VERSION: i64 = 2;
