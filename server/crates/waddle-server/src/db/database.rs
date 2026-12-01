//! Implementation behind the parent module facade.

use super::backend::PoolAdmission;
use super::lineage;
use super::migrations;
use super::Error;
use super::FromStr;
#[cfg(test)]
use super::Path;
use super::SqliteConnectOptions;
use super::SqlitePool;
use super::{connect_backend, DatabaseBackend, MAIN_POOL_ACQUIRE_TIMEOUT};
use super::{debug, info, instrument};
use super::{ConnectionGuard, DatabaseDriver, Transaction};
use std::time::Duration;

/// Database-specific errors.
#[derive(Error, Debug)]
pub enum DatabaseError {
    #[error("Failed to connect to database: {0}")]
    ConnectionFailed(String),

    #[error("Database query failed: {0}")]
    QueryFailed(String),

    /// Fail-closed startup refusal for an append-only migration ledger
    /// violation, rather than an environmental database failure.
    #[error(transparent)]
    MigrationLedger(#[from] migrations::MigrationLedgerError),

    /// Fail-closed readiness refusal for a database whose durable lineage
    /// attestation is missing, malformed, or does not describe this database.
    #[error(transparent)]
    Lineage(#[from] lineage::LineageError),

    /// A migration statement batch (or its ledger record insert) failed while
    /// applying. Carries which migration so a crash-looping pod's log names it.
    #[error("migration v{version} ({description}) failed to apply")]
    MigrationApply {
        version: i64,
        description: String,
        #[source]
        source: Box<DatabaseError>,
    },

    #[error("Internal database error: {0}")]
    Internal(#[from] sqlx::Error),

    /// A per-tenant Turso database failed (ADR-0022).
    #[error("Tenant database error: {0}")]
    Tenant(#[from] waddle_tenancy::TenantDbError),

    /// `DatabaseConfig::pool_size` was 0.
    /// A zero-sized pool can never serve a connection: left unchecked, the
    /// first query against it would instead hang for the pool's acquire
    /// timeout before failing — this rejects the config at construction
    /// time instead.
    #[error("{which} pool size must be at least 1 (got 0)")]
    PoolSizeZero { which: &'static str },
}

/// Driver-independent classification of a [`DatabaseError`], so callers need
/// not match on sqlx or tenant-database error types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseErrorKind {
    /// A unique, foreign-key, check or trigger constraint rejected the write.
    Constraint,
    /// Lock contention or a write conflict; re-running the unit of work may
    /// succeed.
    Busy,
    /// Any other SQL or engine error.
    Sql,
    /// Not a statement failure (connection, pool, ledger, lineage, ...).
    Other,
}

impl DatabaseError {
    pub fn kind(&self) -> DatabaseErrorKind {
        use waddle_tenancy::TenantDbError as T;
        match self {
            Self::Internal(sqlx::Error::Database(error)) => {
                if !matches!(error.kind(), sqlx::error::ErrorKind::Other) {
                    return DatabaseErrorKind::Constraint;
                }
                // SQLite extended result codes keep the primary code in the
                // low byte: 5 = BUSY, 6 = LOCKED.
                match error.code().and_then(|code| code.parse::<u32>().ok()) {
                    Some(code) if matches!(code & 0xff, 5 | 6) => DatabaseErrorKind::Busy,
                    _ => DatabaseErrorKind::Sql,
                }
            }
            Self::Tenant(T::Constraint(_)) => DatabaseErrorKind::Constraint,
            Self::Tenant(T::Busy(_) | T::Conflict(_)) => DatabaseErrorKind::Busy,
            Self::Tenant(T::Sql(_)) => DatabaseErrorKind::Sql,
            Self::MigrationApply { source, .. } => source.kind(),
            _ => DatabaseErrorKind::Other,
        }
    }
}

/// Default main-pool connection cap, preserving the behavior that was
/// hardcoded at both adapters' `.max_connections(10)` before this field
/// existed (ADR-0017 element 12).
pub const DEFAULT_POOL_SIZE: u32 = 10;

/// Configuration for database connections.
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub driver: DatabaseDriver,
    pub database_url: String,
    /// Main/shared pool connection cap (ADR-0017 element 12). Default
    /// [`DEFAULT_POOL_SIZE`], preserving today's hardcoded behavior.
    pub pool_size: u32,
    /// Main-pool acquire timeout. Default [`MAIN_POOL_ACQUIRE_TIMEOUT`]
    /// (sqlx's 30 s); production sets it from `WADDLE_DB_ACQUIRE_TIMEOUT_SECS`.
    pub acquire_timeout: Duration,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            driver: DatabaseDriver::Sqlite,
            database_url: "sqlite::memory:".to_string(),
            pool_size: DEFAULT_POOL_SIZE,
            acquire_timeout: MAIN_POOL_ACQUIRE_TIMEOUT,
        }
    }
}

impl DatabaseConfig {
    pub fn new(driver: DatabaseDriver, database_url: impl Into<String>) -> Self {
        Self {
            driver,
            database_url: database_url.into(),
            pool_size: DEFAULT_POOL_SIZE,
            acquire_timeout: MAIN_POOL_ACQUIRE_TIMEOUT,
        }
    }
}

/// Storage lifetime of a SQLite pool supplied by another store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlitePoolStorage {
    /// Data exists only for the lifetime of the in-memory database.
    InMemory,
    /// Data is backed by a durable SQLite database.
    Persistent,
}

/// Logical database handle.
#[derive(Clone, kameo::Reply)]
pub struct Database {
    pub(in crate::db) backend: DatabaseBackend,
    /// Admission for this logical lane over `backend`.
    pub(in crate::db) admission: PoolAdmission,
    pub(in crate::db) name: String,
    pub(in crate::db) driver: DatabaseDriver,
    /// The configured DSN for URL-backed handles. Callers that log or embed
    /// this value in an error message MUST redact credentials first. Handles
    /// wrapping an externally supplied pool store a synthetic label.
    pub(in crate::db) database_url: String,
}

impl Database {
    /// The SQLite pool behind this handle, so colocated stores (MAM, inbox)
    /// share the ingress database instead of opening a second one.
    pub(crate) fn sqlite_pool(&self) -> Option<&SqlitePool> {
        match &self.backend {
            DatabaseBackend::Sqlite(pool) => Some(pool),
            DatabaseBackend::Tenant(_) => None,
        }
    }

    /// Wrap a per-tenant Turso database. The schema is the consolidated
    /// tenant baseline, provisioned from a template, so migration runners
    /// must be bypassed (see [`Database::schema_is_baseline`]).
    pub fn from_tenant_db(name: &str, db: waddle_tenancy::TenantDb) -> Self {
        Self {
            admission: PoolAdmission::unbounded(MAIN_POOL_ACQUIRE_TIMEOUT),
            database_url: format!("tenant:{}", db.path().display()),
            backend: DatabaseBackend::Tenant(db),
            name: name.to_string(),
            driver: DatabaseDriver::Sqlite,
        }
    }

    /// True when the schema is already the consolidated baseline (a tenant
    /// database provisioned from the template), so callers must skip
    /// `CREATE TABLE`/migration-ledger work instead of running it.
    pub fn schema_is_baseline(&self) -> bool {
        matches!(self.backend, DatabaseBackend::Tenant(_))
    }

    /// Wrap a physical external SQLx pool so shared database helpers can run
    /// against that exact pool without opening a second connection set.
    pub(crate) fn from_sqlite_pool(
        name: &str,
        pool: SqlitePool,
        storage: SqlitePoolStorage,
    ) -> Self {
        Self {
            admission: PoolAdmission::unbounded(pool.options().get_acquire_timeout()),
            backend: DatabaseBackend::Sqlite(pool),
            name: name.to_string(),
            driver: DatabaseDriver::Sqlite,
            database_url: if storage == SqlitePoolStorage::InMemory {
                "sqlite::memory:".to_string()
            } else {
                "sqlite:external-pool".to_string()
            },
        }
    }

    pub async fn in_memory(name: &str) -> Result<Self, DatabaseError> {
        Self::from_config(name, &DatabaseConfig::default()).await
    }

    #[cfg(test)]
    #[instrument(skip_all, fields(path = %path.as_ref().display()))]
    pub async fn open_local(name: &str, path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                DatabaseError::ConnectionFailed(format!(
                    "Failed to create database directory: {}",
                    e
                ))
            })?;
        }
        let database_url = format!("sqlite://{}", path.to_string_lossy());
        Self::from_config(
            name,
            &DatabaseConfig::new(DatabaseDriver::Sqlite, database_url),
        )
        .await
    }

    #[instrument(skip_all, fields(name = %name), err)]
    pub async fn from_config(name: &str, config: &DatabaseConfig) -> Result<Self, DatabaseError> {
        if config.pool_size == 0 {
            return Err(DatabaseError::PoolSizeZero { which: "main" });
        }
        debug!(driver = ?config.driver, "Opening database");
        let backend = connect_backend(
            config.driver,
            &config.database_url,
            config.pool_size,
            config.acquire_timeout,
        )
        .await?;

        info!(
            name = %name,
            driver = ?config.driver,
            pool_size = config.pool_size,
            "Opened database"
        );

        Ok(Self {
            backend,
            admission: PoolAdmission::unbounded(config.acquire_timeout),
            name: name.to_string(),
            driver: config.driver,
            database_url: config.database_url.clone(),
        })
    }

    pub async fn guard(&self) -> Result<ConnectionGuard, DatabaseError> {
        Ok(ConnectionGuard::new(
            self.backend.clone(),
            self.admission.clone(),
        ))
    }

    /// Begin a database transaction.
    ///
    /// Multiple statements executed against the returned [`Transaction`]
    /// share a single connection and are committed atomically by
    /// [`Transaction::commit`] (or rolled back on drop). Use this when you
    /// need an invariant — like XEP-0237's "ver identifies the roster
    /// state" — to hold across multiple writes that must commit together
    /// or not at all.
    pub async fn begin(&self) -> Result<Transaction<'_>, DatabaseError> {
        let acquisition_deadline = self.admission.acquisition_deadline();
        let permit = self.admission.acquire_until(acquisition_deadline).await?;
        Transaction::begin(&self.backend, permit, acquisition_deadline).await
    }

    /// Begin a read-only transaction. On a tenant database this is a snapshot
    /// on a read connection and writes fail; on SQLite it is a plain `begin`.
    pub async fn begin_read(&self) -> Result<Transaction<'_>, DatabaseError> {
        match &self.backend {
            DatabaseBackend::Tenant(db) => {
                Transaction::begin_tenant(db, waddle_tenancy::tenant_db::TxMode::Read).await
            }
            DatabaseBackend::Sqlite(_) => self.begin().await,
        }
    }

    /// Begin a transaction that acquires the database write lock
    /// immediately. Use this for transactions that perform writes after
    /// a read, to avoid SQLite deadlocks when two connections both
    /// start as readers and then try to upgrade to writers.
    pub async fn begin_immediate(&self) -> Result<Transaction<'_>, DatabaseError> {
        let acquisition_deadline = self.admission.acquisition_deadline();
        let permit = self.admission.acquire_until(acquisition_deadline).await?;
        Transaction::begin_immediate(&self.backend, permit, acquisition_deadline).await
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn driver(&self) -> DatabaseDriver {
        self.driver
    }

    /// Whether this handle is backed by SQLite's process-local in-memory
    /// database. This is deliberately derived from the opened handle rather
    /// than configuration-source presence: an XMPP-specific URL may be unset
    /// while still resolving to a durable `WADDLE_DATABASE_URL` database.
    pub fn is_in_memory_sqlite(&self) -> bool {
        self.driver == DatabaseDriver::Sqlite && sqlite_url_is_in_memory(&self.database_url)
    }

    /// The configured DSN for URL-backed handles; handles wrapping an
    /// externally supplied pool return a synthetic label. This MAY carry
    /// credentials in its userinfo component; callers that log or embed it in
    /// a user-facing error MUST redact first.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }

    /// Export the alertable DB health-check failure counter. The probe
    /// spans that used to carry this signal are suppressed as trace
    /// noise (#1438). Shared with the pool so its ask-failure branch
    /// (actor unreachable — [`Database::health_check`] never runs)
    /// counts through the same instrument.
    pub(crate) fn record_health_check_failure() {
        waddle_xmpp::counter_add!(
            "waddle.db.health_check.failed",
            "1",
            "Database health-check failures (failed probe query, unavailable \
             connection, or unreachable DB actor), across the readiness and \
             detailed-health paths.",
            1,
        );
    }

    #[instrument(skip_all, fields(name = %self.name), err)]
    pub async fn health_check(&self) -> Result<bool, DatabaseError> {
        // The deepest common point of every database health probe — the
        // pool's actor ask (readiness, detailed health) lands here;
        // liveness (`/health`) never probes the database. The probe-driven
        // `health_check` spans are suppressed as trace noise (#1438), so
        // the counter is the alertable failure signal for all of them.
        let conn = match self.guard().await {
            Ok(conn) => conn,
            Err(e) => {
                crate::telemetry::mark_span_error("database health check guard failed");
                Self::record_health_check_failure();
                return Err(e);
            }
        };
        match conn.query("SELECT 1", ()).await {
            Ok(_) => Ok(true),
            Err(e) => {
                crate::telemetry::mark_span_error("database health check failed");
                tracing::warn!(error = %e, "Database health check failed");
                Self::record_health_check_failure();
                Ok(false)
            }
        }
    }

    #[cfg(test)]
    #[instrument(skip_all, fields(name = %self.name))]
    pub async fn execute(&self, sql: &str) -> Result<u64, DatabaseError> {
        let conn = self.guard().await?;
        conn.execute(sql, ()).await
    }
}

pub(crate) fn sqlite_url_is_in_memory(database_url: &str) -> bool {
    let trimmed = database_url.trim().to_ascii_lowercase();
    let base = trimmed
        .split_once('?')
        .map_or(trimmed.as_str(), |(base, _)| base);
    if matches!(
        base,
        ":memory:" | "sqlite::memory:" | "sqlite://{memory}:" | "sqlite:///{memory}:"
    ) || base == "file::memory:"
        || base.ends_with("://file::memory:")
        || base.ends_with(":file::memory:")
        || super::sqlite_url_query_requests_memory(&trimmed)
    {
        return true;
    }
    SqliteConnectOptions::from_str(database_url)
        .map(|options| {
            let filename = options
                .get_filename()
                .to_string_lossy()
                .to_ascii_lowercase();
            filename == ":memory:"
                || filename == "file::memory:"
                // sqlx names shared in-memory databases exactly
                // `sqlx-in-memory-<digits>` with no directory component; a
                // durable file that merely resembles the marker
                // (`sqlx-in-memory-prod.db`, `/var/.../sqlx-in-memory-x`)
                // must stay durable.
                || (!filename.contains('/')
                    && filename
                        .strip_prefix("sqlx-in-memory-")
                        .is_some_and(|rest| {
                            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                        }))
        })
        .unwrap_or(false)
}

pub(in crate::db) fn sqlite_url_query_requests_memory(database_url: &str) -> bool {
    let Some((_, query)) = database_url.split_once('?') else {
        return false;
    };
    query.split('&').any(|param| {
        param
            .split_once('=')
            .is_some_and(|(key, value)| key == "mode" && value == "memory")
    })
}
