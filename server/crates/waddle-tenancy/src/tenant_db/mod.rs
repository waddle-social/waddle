//! Per-tenant database actor.
//!
//! Each open tenant database file is owned by exactly one dedicated OS thread
//! that holds the only `turso::Connection`. turso calls block the calling
//! thread and are not cancellation safe, so no tokio worker ever touches a
//! connection: every request is a message, and a transaction is one
//! synchronous closure that runs to completion on the owner thread. Dropping a
//! caller's future can therefore never interleave statements or leave a
//! transaction open (see ADR-0022 and the PR 0 gate results).
//!
//! No turso types appear in this API. Provisioning goes through a prebuilt
//! template file ([`build_template`], [`provision_from_template`]) and opening
//! a tenant never re-runs the baseline DDL: it checks the schema version and
//! applies forward migrations to an older file.

mod blocking;
mod error;
mod handle;
mod observe;
mod options;
mod stmt_cache;
mod template;
mod tx;
mod tx_control;
mod value;
mod worker;

pub use error::TenantDbError;
pub use handle::TenantDb;
pub use observe::{
    set_tx_observer, BatchEnd, BatchReport, ConnRole, JobReport, StmtCacheReport, TxEnd,
    TxObserver, TxReport, TxSite, OVERFLOW_LABEL,
};
pub use options::{
    OpenLimit, TenantDbOptions, DEFAULT_GROUP_COMMIT_BUDGET, DEFAULT_GROUP_COMMIT_MAX,
    DEFAULT_MAX_OPEN,
};
pub use template::{build_template, provision_from_template};
pub use tx::{
    reentrancy_scope, SavepointStep, StmtCacheRoleStats, StmtCacheStats, TenantTxHandle, TxMode,
    TxStats,
};
pub use value::{Row, Value};
pub use worker::Tx;
