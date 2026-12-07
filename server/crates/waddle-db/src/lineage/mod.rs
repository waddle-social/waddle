//! Durable database lineage attestation.
//!
//! `_lineage` is intentionally bootstrap-managed rather than migration-ledger
//! managed: it must be visible to old binaries during a rolling deployment.

mod config;
mod engine;
mod error;
mod record;
mod registry;
mod sql;
mod tenant;

pub use config::{LineageConfig, LineageConfigError};
pub use engine::{
    adopt_if_matched, enroll, ensure_table, verify, verify_in_transaction,
    verify_in_write_transaction, AdoptOutcome, AttestedLineage,
};
pub use error::LineageError;
pub use record::{DeploymentUuid, LineageAction, LineageRecord, LineageUuid};
pub use registry::{
    DatabaseLineageAttestor, DurableStore, LineageAttestor, LineageRegistry,
    LineageRegistryBuilder, LineageRegistryEntry, LineageReport, LineageStatus, LineageTopology,
};
pub use tenant::{
    adopt_tenant_if_matched, bootstrap_tenant, enroll_if_never_activated, tenant_lineage_registry,
    verify_tenant, TenantLineageAttestor,
};

#[cfg(test)]
mod tests;
