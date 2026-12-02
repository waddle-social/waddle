use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::join_all;
use sqlx::sqlite::SqlitePool;

use crate::config::LineageConfig;
use crate::db::{Database, DatabaseDriver, DatabaseError};

use super::{verify, verify_via_sqlite_pool, AttestedLineage};

/// A durable storage boundary whose readiness is attested by this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DurableStore {
    Global,
    /// One tenant's whole database (ADR-0022): every store of the tenant
    /// lives in it, so the other boundaries alias this one.
    Tenant,
    Mam,
    Sm,
    PendingDelivery,
    Inbox,
    Pubsub,
    SpacesMetadata,
    ChannelSpaceLinks,
}

impl fmt::Display for DurableStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Global => "global",
            Self::Tenant => "tenant",
            Self::Mam => "mam",
            Self::Sm => "sm",
            Self::PendingDelivery => "pending_delivery",
            Self::Inbox => "inbox",
            Self::Pubsub => "pubsub",
            Self::SpacesMetadata => "spaces_metadata",
            Self::ChannelSpaceLinks => "channel_space_links",
        })
    }
}

/// A typed, redaction-safe readiness reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineageStatus {
    Initializing,
    MissingLineage,
    DeploymentUuidMismatch,
    /// The lineage table or row is structurally unusable (unknown format,
    /// invalid UUIDs, multiple rows, missing columns).
    MalformedLineage,
    /// The ingress protocol epoch is bound to a different lineage than the
    /// database holds (a restore or copy that kept the epoch row).
    EpochLineageMismatch,
    /// A transport-level failure (connection loss, pool exhaustion) kept the
    /// probe from reaching the database at all. Transient by construction.
    ProbeError,
    ProbeTimeout,
    VerificationFailed,
}

impl LineageStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::MissingLineage => "missing_lineage",
            Self::DeploymentUuidMismatch => "deployment_uuid_mismatch",
            Self::MalformedLineage => "malformed_lineage",
            Self::EpochLineageMismatch => "epoch_lineage_mismatch",
            Self::ProbeError => "probe_error",
            Self::ProbeTimeout => "probe_timeout",
            Self::VerificationFailed => "verification_failed",
        }
    }
}

/// A pool-specific attestation result. The pool owns the physical connection
/// used for the query; registry callers never pass DSNs through readiness.
#[async_trait]
pub trait LineageAttestor: Send + Sync {
    async fn attest(&self, config: &LineageConfig) -> Result<AttestedLineage, DatabaseError>;
    fn driver(&self) -> DatabaseDriver;
}

#[derive(Clone)]
pub struct DatabaseLineageAttestor {
    database: Database,
}

#[derive(Clone)]
pub enum SqlxLineageBackend {
    Sqlite(SqlitePool),
}

#[derive(Clone)]
pub struct SqlxLineageAttestor {
    backend: SqlxLineageBackend,
}

impl DatabaseLineageAttestor {
    pub fn new(database: Database) -> Self {
        Self { database }
    }
}

impl SqlxLineageAttestor {
    pub fn from_sqlite(pool: SqlitePool) -> Self {
        Self {
            backend: SqlxLineageBackend::Sqlite(pool),
        }
    }
}

#[async_trait]
impl LineageAttestor for DatabaseLineageAttestor {
    async fn attest(&self, config: &LineageConfig) -> Result<AttestedLineage, DatabaseError> {
        verify(&self.database, config).await
    }

    fn driver(&self) -> DatabaseDriver {
        self.database.driver()
    }
}

#[async_trait]
impl LineageAttestor for SqlxLineageAttestor {
    async fn attest(&self, config: &LineageConfig) -> Result<AttestedLineage, DatabaseError> {
        match &self.backend {
            SqlxLineageBackend::Sqlite(pool) => verify_via_sqlite_pool(pool, config).await,
        }
    }

    fn driver(&self) -> DatabaseDriver {
        match &self.backend {
            SqlxLineageBackend::Sqlite(_) => DatabaseDriver::Sqlite,
        }
    }
}

/// Store topology: probes prove the pool they represent, aliases do not
/// duplicate shared pools, and ephemeral stores are exempt outside cluster mode.
pub enum LineageTopology {
    Probe {
        attestor: Arc<dyn LineageAttestor>,
        /// Set once on the first successful attestation. A pool's identity
        /// is treated as stable across transport failures.
        last_good: std::sync::OnceLock<AttestedLineage>,
    },
    Alias {
        of: DurableStore,
    },
    Ephemeral,
}

pub struct LineageRegistryEntry {
    pub store: DurableStore,
    pub topology: LineageTopology,
}

/// Immutable startup snapshot. It is assembled off-state and published once.
pub struct LineageRegistry {
    entries: Vec<LineageRegistryEntry>,
}

#[derive(Default)]
pub struct LineageRegistryBuilder {
    entries: Vec<LineageRegistryEntry>,
}

impl LineageRegistryBuilder {
    pub fn register_probe(&mut self, store: DurableStore, attestor: Arc<dyn LineageAttestor>) {
        self.entries.push(LineageRegistryEntry {
            store,
            topology: LineageTopology::Probe {
                attestor,
                last_good: std::sync::OnceLock::new(),
            },
        });
    }

    pub fn register_database(&mut self, store: DurableStore, database: Database) {
        self.register_probe(store, Arc::new(DatabaseLineageAttestor::new(database)));
    }

    pub fn register_alias(&mut self, store: DurableStore, of: DurableStore) {
        self.entries.push(LineageRegistryEntry {
            store,
            topology: LineageTopology::Alias { of },
        });
    }

    pub fn register_ephemeral(&mut self, store: DurableStore) {
        self.entries.push(LineageRegistryEntry {
            store,
            topology: LineageTopology::Ephemeral,
        });
    }

    pub fn seal(self) -> LineageRegistry {
        LineageRegistry::new(self.entries)
    }
}

impl LineageRegistry {
    pub fn new(entries: Vec<LineageRegistryEntry>) -> Self {
        Self { entries }
    }

    /// Inspect the recorded topology in integration tests.
    #[cfg(feature = "test-support")]
    pub fn alias_target_for_test(&self, store: DurableStore) -> Option<DurableStore> {
        self.entries.iter().find_map(|entry| match entry {
            LineageRegistryEntry {
                store: found,
                topology: LineageTopology::Alias { of },
            } if *found == store => Some(*of),
            _ => None,
        })
    }

    /// `probe_timeout` bounds EACH boundary's probe individually so one
    /// stalled pool cannot withhold another boundary's already-definitive
    /// answer from the report. A timed-out probe keeps a previously proven
    /// result.
    pub async fn attest(
        &self,
        config: &LineageConfig,
        probe_timeout: std::time::Duration,
    ) -> LineageReport {
        let mut failures = Vec::new();
        let probes = self
            .entries
            .iter()
            .filter_map(|entry| match &entry.topology {
                LineageTopology::Probe {
                    attestor,
                    last_good,
                } => Some((entry.store, Arc::clone(attestor), last_good)),
                LineageTopology::Alias { .. } | LineageTopology::Ephemeral => None,
            });
        let results = join_all(probes.map(|(store, attestor, last_good)| async move {
            let outcome = tokio::time::timeout(probe_timeout, attestor.attest(config)).await;
            (store, last_good, outcome)
        }))
        .await;
        for (store, last_good, outcome) in results {
            let result = match outcome {
                Ok(result) => result,
                Err(_) => match last_good.get() {
                    Some(_) => {
                        tracing::warn!(
                            store = %store,
                            "lineage probe timed out on a previously proven boundary; keeping the proven attestation"
                        );
                        continue;
                    }
                    None => {
                        failures.push((store, LineageStatus::ProbeTimeout));
                        continue;
                    }
                },
            };
            match result {
                Ok(attested) => {
                    let _ = last_good.set(attested);
                }
                // Sticky success applies only to a whitelisted transport-level
                // error on an already proven boundary.
                Err(error) => match (is_transport_error(&error), last_good.get()) {
                    (false, _) | (_, None) => {
                        tracing::warn!(
                            store = %store,
                            error = %error,
                            "lineage attestation probe failed"
                        );
                        failures.push((store, status_for_error(&error)));
                    }
                    (true, Some(_)) => {
                        tracing::warn!(
                            store = %store,
                            error = %error,
                            "lineage probe hit a transport error on a previously proven boundary; keeping the proven attestation"
                        );
                    }
                },
            }
        }
        LineageReport { failures }
    }
}

fn status_for_error(error: &DatabaseError) -> LineageStatus {
    match error {
        DatabaseError::Lineage(super::LineageError::MissingRow) => LineageStatus::MissingLineage,
        DatabaseError::Lineage(super::LineageError::DeploymentUuidMismatch { .. })
        | DatabaseError::Lineage(super::LineageError::DeploymentUuidUnconfigured { .. }) => {
            LineageStatus::DeploymentUuidMismatch
        }
        DatabaseError::Lineage(
            super::LineageError::UnknownFormat { .. }
            | super::LineageError::MalformedTable { .. }
            | super::LineageError::InvalidUuid { .. },
        ) => LineageStatus::MalformedLineage,
        DatabaseError::Lineage(super::LineageError::EpochLineageMismatch { .. }) => {
            LineageStatus::EpochLineageMismatch
        }
        error if is_transport_error(error) => LineageStatus::ProbeError,
        _ => LineageStatus::VerificationFailed,
    }
}

/// Whitelist of errors that mean "the database was unreachable", as opposed
/// to "the database answered something disqualifying". Only these are
/// eligible for sticky-success at readiness and for the bounded startup
/// retry (after which a transient-only failure exits the process so the
/// restart reruns a full bootstrap); everything else is definitive.
fn is_transport_error(error: &DatabaseError) -> bool {
    match error {
        DatabaseError::ConnectionFailed(_) => true,
        DatabaseError::Internal(source) => matches!(
            source,
            sqlx::Error::Io(_)
                | sqlx::Error::Tls(_)
                | sqlx::Error::Protocol(_)
                | sqlx::Error::PoolTimedOut
                | sqlx::Error::PoolClosed
                | sqlx::Error::WorkerCrashed
        ),
        // A tenant database that is closed, busy or whose file cannot be read
        // did not answer; a schema or SQL error did.
        DatabaseError::Tenant(source) => {
            use waddle_tenancy::TenantDbError as T;
            matches!(
                source,
                T::Busy(_)
                    | T::Conflict(_)
                    | T::Io { .. }
                    | T::Closed
                    | T::TooManyOpen { .. }
                    | T::TransactionTimedOut
            )
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Default)]
pub struct LineageReport {
    failures: Vec<(DurableStore, LineageStatus)>,
}

impl LineageReport {
    pub fn is_attested(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn failures(&self) -> &[(DurableStore, LineageStatus)] {
        &self.failures
    }

    pub fn timeout() -> Self {
        Self {
            failures: vec![(DurableStore::Global, LineageStatus::ProbeTimeout)],
        }
    }

    pub fn initializing() -> Self {
        Self {
            failures: vec![(DurableStore::Global, LineageStatus::Initializing)],
        }
    }

    /// True when every failure is transport-class (unreachable database /
    /// deadline), i.e. nothing definitive disqualified a boundary. The
    /// startup gate exits the process for this class (restart reruns a full
    /// bootstrap) instead of latching the alive-unready state.
    pub fn is_transient_only(&self) -> bool {
        !self.failures.is_empty()
            && self.failures.iter().all(|(_, status)| {
                matches!(
                    status,
                    LineageStatus::ProbeError | LineageStatus::ProbeTimeout
                )
            })
    }
}

#[cfg(test)]
mod transport_classification_tests {
    use super::is_transport_error;

    use crate::db::DatabaseError;

    #[test]
    fn pool_and_io_class_errors_are_transport() {
        assert!(is_transport_error(&DatabaseError::Internal(
            sqlx::Error::PoolTimedOut
        )));
        assert!(is_transport_error(&DatabaseError::ConnectionFailed(
            "refused".to_string()
        )));
    }

    #[test]
    fn typed_lineage_refusals_are_definitive() {
        assert!(!is_transport_error(&DatabaseError::Lineage(
            super::super::LineageError::MissingRow
        )));
    }
}
