//! Implementation behind the parent module facade.

use super::lineage;
use super::scratch::{self, scratch_root};
use super::{ConnectionGuard, Transaction, WriteTransaction};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use thiserror::Error;
use tracing::{debug, info, instrument};
use waddle_tenancy::tenant_db::{TxMode, TxSite};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};

/// Database-specific errors.
#[derive(Error, Debug)]
pub enum DatabaseError {
    #[error("Failed to connect to database: {0}")]
    ConnectionFailed(String),

    #[error("Database query failed: {0}")]
    QueryFailed(String),

    /// Fail-closed readiness refusal for a database whose durable lineage
    /// attestation is missing, malformed, or does not describe this database.
    #[error(transparent)]
    Lineage(#[from] lineage::LineageError),

    /// A per-tenant Turso database failed (ADR-0022).
    #[error("Tenant database error: {0}")]
    Tenant(#[from] waddle_tenancy::TenantDbError),
}

/// Why a [`Database::write`] closure transaction failed: the caller's own
/// error, or the database ending the transaction.
enum WriteFailure<E> {
    Closure(E),
    Database(DatabaseError),
}

impl<E> From<waddle_tenancy::TenantDbError> for WriteFailure<E> {
    fn from(error: waddle_tenancy::TenantDbError) -> Self {
        Self::Database(DatabaseError::from(error))
    }
}

/// Driver-independent classification of a [`DatabaseError`], so callers need
/// not match on tenant-database error types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseErrorKind {
    /// A unique, foreign-key, check or trigger constraint rejected the write.
    Constraint,
    /// Lock contention or a write conflict; re-running the unit of work may
    /// succeed.
    Busy,
    /// The write batch the unit of work ran in was rolled back before its
    /// commit by another member's engine error. Nothing of it is durable, so
    /// even a commit that was already requested did not happen; re-running is
    /// safe.
    RolledBack,
    /// Any other SQL or engine error.
    Sql,
    /// Not a statement failure (connection, lineage, ...).
    Other,
}

impl DatabaseError {
    pub fn kind(&self) -> DatabaseErrorKind {
        use waddle_tenancy::TenantDbError as T;
        match self {
            Self::Tenant(T::Constraint(_)) => DatabaseErrorKind::Constraint,
            Self::Tenant(T::Busy(_) | T::Conflict(_)) => DatabaseErrorKind::Busy,
            Self::Tenant(T::BatchRolledBack) => DatabaseErrorKind::RolledBack,
            Self::Tenant(T::Sql(_)) => DatabaseErrorKind::Sql,
            _ => DatabaseErrorKind::Other,
        }
    }
}

/// Configuration for opening a database handle.
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    /// `sqlite::memory:` for a private throwaway tenant database, or a
    /// `sqlite://<path>` / filesystem path for a tenant database file.
    pub database_url: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            database_url: "sqlite::memory:".to_string(),
        }
    }
}

impl DatabaseConfig {
    pub fn new(database_url: impl Into<String>) -> Self {
        Self {
            database_url: database_url.into(),
        }
    }
}

/// Logical database handle over one per-tenant Turso database (ADR-0022).
#[derive(Clone, kameo::Reply)]
pub struct Database {
    pub(crate) db: TenantDb,
    pub(crate) name: String,
    pub(crate) database_url: String,
    /// Keeps a provisioned throwaway database's directory alive for as long
    /// as any clone of this handle is.
    _scratch: Option<Arc<tempfile::TempDir>>,
}

/// Baseline template shared by every database this process provisions.
static TEMPLATE: tokio::sync::OnceCell<PathBuf> = tokio::sync::OnceCell::const_new();

/// Files already opened by this process, so a second handle to the same file
/// shares its owner thread instead of opening a second owner.
static OPEN_FILES: OnceLock<Mutex<std::collections::HashMap<PathBuf, TenantDb>>> = OnceLock::new();

fn connection_failed(context: &str, error: impl std::fmt::Display) -> DatabaseError {
    DatabaseError::ConnectionFailed(format!("{context}: {error}"))
}

async fn baseline_template() -> Result<&'static Path, DatabaseError> {
    let path = TEMPLATE
        .get_or_try_init(|| async {
            // One template per baseline, shared by every process: a template
            // per process id leaked one file per test process and filled
            // memory-backed scratch storage under nextest.
            let dir = scratch_root().join(format!(
                "waddle-tenant-template-v{TENANT_SCHEMA_VERSION}-{:016x}",
                baseline_fingerprint()
            ));
            let path = dir.join("template.db");
            // Only ever published whole (below), so an existing file is complete.
            if path.is_file() {
                return Ok::<_, DatabaseError>(path);
            }
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| connection_failed("create template directory", e))?;
            let staging = dir.join(format!("template.db.{}", std::process::id()));
            let _ = tokio::fs::remove_file(&staging).await;
            build_template(&staging, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION).await?;
            // hard_link never replaces a template another process published
            // first; both are built from the same baseline.
            let published = match tokio::fs::hard_link(&staging, &path).await {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    Err(connection_failed("publish template", e))
                }
                _ => Ok(path),
            };
            let _ = tokio::fs::remove_file(&staging).await;
            published
        })
        .await?;
    Ok(path.as_path())
}

/// Identifies the baseline DDL, so a changed baseline never reuses a stale
/// shared template.
fn baseline_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    TENANT_BASELINE_SQL.hash(&mut hasher);
    hasher.finish()
}

fn tenant_options() -> TenantDbOptions {
    TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION)
}

/// The filesystem path a `sqlite:` URL (or bare path) names.
fn sqlite_url_path(database_url: &str) -> &str {
    let trimmed = database_url.trim();
    let base = trimmed.split_once('?').map_or(trimmed, |(base, _)| base);
    base.strip_prefix("sqlite://")
        .or_else(|| base.strip_prefix("sqlite:"))
        .unwrap_or(base)
}

impl Database {
    /// Wrap a per-tenant Turso database. The schema is the consolidated
    /// tenant baseline, provisioned from a template.
    pub fn from_tenant_db(name: &str, db: TenantDb) -> Self {
        Self {
            database_url: format!("tenant:{}", db.path().display()),
            db,
            name: name.to_string(),
            _scratch: None,
        }
    }

    /// Stop the database's owner thread after its queued work and close the
    /// file. Every clone of this handle fails with a closed-database error
    /// afterwards, which is how a purged tenant's sessions lose its data.
    pub async fn close(&self) -> Result<(), DatabaseError> {
        self.db.clone().close().await.map_err(DatabaseError::from)
    }

    /// The tenant database behind this handle.
    #[cfg(any(test, feature = "test-support"))]
    pub fn tenant_db(&self) -> &TenantDb {
        &self.db
    }

    /// Number of schema objects (tables, indexes, triggers) in the database.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn schema_object_count(&self) -> i64 {
        let conn = self.guard().await.expect("guard");
        let mut rows = conn
            .query("SELECT COUNT(*) FROM sqlite_master", ())
            .await
            .expect("count schema objects");
        rows.next()
            .await
            .expect("next")
            .expect("count row")
            .get::<i64>(0)
            .expect("decode count")
    }

    /// True when the schema is the consolidated baseline. Every database is
    /// provisioned from it, so callers skip `CREATE TABLE` work.
    pub fn schema_is_baseline(&self) -> bool {
        true
    }

    /// A private throwaway tenant database provisioned from the baseline
    /// template in a temporary directory that lives as long as the handle.
    pub async fn in_memory(name: &str) -> Result<Self, DatabaseError> {
        Self::from_config(name, &DatabaseConfig::default()).await
    }

    #[cfg(any(test, feature = "test-support"))]
    #[instrument(skip_all, fields(path = %path.as_ref().display()))]
    pub async fn open_local(name: &str, path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let path = path.as_ref();
        Self::from_config(
            name,
            &DatabaseConfig::new(format!("sqlite://{}", path.to_string_lossy())),
        )
        .await
    }

    #[instrument(skip_all, fields(name = %name), err)]
    pub async fn from_config(name: &str, config: &DatabaseConfig) -> Result<Self, DatabaseError> {
        debug!("Opening database");
        let (db, scratch) = if sqlite_url_is_in_memory(&config.database_url) {
            let template = baseline_template().await?;
            let process_root =
                scratch::process_root().map_err(|e| connection_failed("create scratch root", e))?;
            let dir = tempfile::Builder::new()
                .prefix("tenant-")
                .tempdir_in(process_root)
                .map_err(|e| connection_failed("create scratch directory", e))?;
            let path = dir.path().join("tenant.db");
            provision_from_template(template, &path).await?;
            let db = TenantDb::open(&path, tenant_options()).await?;
            (db, Some(Arc::new(dir)))
        } else {
            (
                Self::open_file(sqlite_url_path(&config.database_url)).await?,
                None,
            )
        };

        info!(name = %name, "Opened database");

        Ok(Self {
            db,
            name: name.to_string(),
            database_url: config.database_url.clone(),
            _scratch: scratch,
        })
    }

    /// Open (provisioning when absent) the tenant database file at `path`,
    /// reusing the owner this process already holds for it.
    async fn open_file(path: &str) -> Result<TenantDb, DatabaseError> {
        let path = PathBuf::from(path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| connection_failed("create database directory", e))?;
        }
        let key = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
        let registry = OPEN_FILES.get_or_init(Default::default);
        if let Some(open) = registry
            .lock()
            .map_err(|_| connection_failed("open database registry", "poisoned"))?
            .get(&key)
        {
            return Ok(open.clone());
        }
        if !path.exists() {
            provision_from_template(baseline_template().await?, &path).await?;
        }
        let db = TenantDb::open(&path, tenant_options()).await?;
        registry
            .lock()
            .map_err(|_| connection_failed("open database registry", "poisoned"))?
            .insert(key, db.clone());
        Ok(db)
    }

    pub async fn guard(&self) -> Result<ConnectionGuard, DatabaseError> {
        Ok(ConnectionGuard::new(self.db.clone()))
    }

    /// Begin a database transaction.
    ///
    /// Statements executed against the returned [`Transaction`] run on the
    /// tenant's owner thread in order and are committed atomically by
    /// [`Transaction::commit`] (or rolled back on drop). Use this when an
    /// invariant, like XEP-0237's "ver identifies the roster state", must
    /// hold across multiple writes that commit together or not at all.
    ///
    /// Not an `async fn`: `#[track_caller]` captures the caller's source
    /// location as the writer-hold metric's `site` label. Wrappers that want
    /// their own caller's label do the same and call
    /// [`Database::begin_at`].
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn begin(&self) -> impl Future<Output = Result<Transaction<'_>, DatabaseError>> + '_ {
        self.begin_at(TxSite::caller())
    }

    /// Fail the `COMMIT` of the next group commit on the writer (nothing it
    /// holds becomes durable): the failure every command of that batch that
    /// had succeeded receives.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inject_fail_next_batch_commit(&self) {
        self.db.inject_fail_next_batch_commit();
    }

    /// [`Database::begin`] for a call site captured by a wrapper.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn begin_at(&self, site: TxSite) -> Result<Transaction<'_>, DatabaseError> {
        Transaction::begin(&self.db, TxMode::Write, site).await
    }

    /// Begin a read-only transaction: a snapshot on a read connection, where
    /// writes fail.
    #[track_caller]
    pub fn begin_read(&self) -> impl Future<Output = Result<Transaction<'_>, DatabaseError>> + '_ {
        self.begin_read_at(TxSite::caller())
    }

    /// [`Database::begin_read`] for a call site captured by a wrapper.
    pub async fn begin_read_at(&self, site: TxSite) -> Result<Transaction<'_>, DatabaseError> {
        Transaction::begin(&self.db, TxMode::Read, site).await
    }

    /// Begin a transaction that takes the write lock immediately. Use this
    /// for transactions that write after a read.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn begin_immediate(
        &self,
    ) -> impl Future<Output = Result<Transaction<'_>, DatabaseError>> + '_ {
        self.begin_at(TxSite::caller())
    }

    /// Run `f` as one write transaction (`BEGIN IMMEDIATE` .. `COMMIT`)
    /// entirely on the tenant's owner thread, so the writer is held only for
    /// the closure's own run and never across an await.
    ///
    /// The transaction rolls back if `f` returns `Err` or panics (a panic
    /// surfaces as a [`DatabaseError`] converted into `E`). `BEGIN` and
    /// `COMMIT` are retried on contention; `f` is never re-run. Once the owner
    /// thread has started the closure it runs to completion even if this
    /// future is dropped.
    ///
    /// Reported like [`Database::begin`]: the `waddle_db_writer_*` metrics
    /// carry the `site` of the code that called `write`. Not an `async fn`, for
    /// the same `#[track_caller]` reason.
    #[track_caller]
    pub fn write<T, E, F>(&self, f: F) -> impl Future<Output = Result<T, E>> + '_
    where
        T: Send + 'static,
        E: From<DatabaseError> + Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, E> + Send + 'static,
    {
        self.write_at(TxSite::caller(), f)
    }

    /// [`Database::write`] for a call site captured by a wrapper.
    pub async fn write_at<T, E, F>(&self, site: TxSite, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<DatabaseError> + Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, E> + Send + 'static,
    {
        let outcome = self
            .db
            .transaction_at(site, move |tx| {
                f(&mut WriteTransaction::new(tx)).map_err(WriteFailure::Closure)
            })
            .await;
        outcome.map_err(|failure| match failure {
            WriteFailure::Closure(error) => error,
            WriteFailure::Database(error) => E::from(error),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this handle is backed by SQLite's process-local in-memory
    /// database. This is deliberately derived from the opened handle rather
    /// than configuration-source presence: an XMPP-specific URL may be unset
    /// while still resolving to a durable `WADDLE_DATABASE_URL` database.
    pub fn is_in_memory_sqlite(&self) -> bool {
        sqlite_url_is_in_memory(&self.database_url)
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
    pub fn record_health_check_failure() {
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

    #[cfg(any(test, feature = "test-support"))]
    #[instrument(skip_all, fields(name = %self.name))]
    pub async fn execute(&self, sql: &str) -> Result<u64, DatabaseError> {
        let conn = self.guard().await?;
        conn.execute(sql, ()).await
    }
}

pub fn sqlite_url_is_in_memory(database_url: &str) -> bool {
    let trimmed = database_url.trim().to_ascii_lowercase();
    let filename = sqlite_url_path(&trimmed);
    filename == ":memory:"
        || filename == "file::memory:"
        || filename.ends_with("://file::memory:")
        || filename.ends_with(":file::memory:")
        || filename == "//{memory}:"
        || filename == "///{memory}:"
        || trimmed
            .split_once('?')
            .is_some_and(|(_, query)| query.split('&').any(|param| param == "mode=memory"))
}
