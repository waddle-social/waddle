//! Durable database lineage attestation.
//!
//! `_lineage` is intentionally bootstrap-managed rather than migration-ledger
//! managed: it must be visible to old binaries during a rolling deployment.

mod engine;
mod error;
mod record;
mod registry;
mod sql;
mod tenant;

pub(crate) use engine::verify_in_transaction;
pub use engine::{
    adopt_if_matched, enroll, ensure_table, sqlite_pool_is_in_memory, verify,
    verify_via_sqlite_pool, AdoptOutcome, AttestedLineage,
};
pub use error::LineageError;
pub use record::{DeploymentUuid, LineageAction, LineageRecord, LineageUuid};
pub use registry::{
    DatabaseLineageAttestor, DurableStore, LineageAttestor, LineageRegistry,
    LineageRegistryBuilder, LineageRegistryEntry, LineageReport, LineageStatus, LineageTopology,
    SqlxLineageAttestor,
};
pub use tenant::{
    adopt_tenant_if_matched, bootstrap_tenant, tenant_lineage_registry, verify_tenant,
    TenantLineageAttestor,
};

#[cfg(test)]
mod tests;
