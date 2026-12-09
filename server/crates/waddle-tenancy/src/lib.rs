//! Structural tenant isolation runtime: `TenantDb`,
//! `TursoPlacementLeaseStore`, SPIFFE X.509 SAN extraction, and `BootInstant`
//! quiesce/drain controllers.

pub mod placement_turso;
pub mod quiesce;
pub mod spiffe_x509;
pub mod tenant_db;
pub mod tenant_schema;

pub use placement_turso::{TursoPlacementLeaseStore, MAX_LEASE_TTL_MS};
pub use quiesce::{
    drain_timeout_from_env, HandoffOutcome, LocalLeaseGuard, PlacementTraceEmitter,
    QuiesceController, QuiesceError, DEFAULT_DRAIN_TIMEOUT_SECS,
};
pub use spiffe_x509::{extract_spiffe_id_from_der, spiffe_matches_cell_role, SpiffeCertError};
pub use tenant_db::{
    build_template, provision_from_template, reentrancy_scope, set_tx_observer, BatchEnd,
    BatchReport, ConnRole, JobReport, OpenLimit, Row as TenantRow, StmtCacheReport,
    StmtCacheRoleStats, StmtCacheStats, TenantDb, TenantDbError, TenantDbOptions, Tx as TenantTx,
    TxEnd, TxObserver, TxReport, TxSite, Value as TenantValue,
};
