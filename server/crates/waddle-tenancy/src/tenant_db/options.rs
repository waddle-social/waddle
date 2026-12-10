//! Options and the open-database limiter.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::tenant_db::error::TenantDbError;
use crate::tenant_schema::{TenantMigration, TENANT_MIGRATIONS};

/// Default cap on simultaneously open tenant databases.
pub const DEFAULT_MAX_OPEN: usize = 1024;

/// Default cap on write commands committed together. The J0 benchmark found
/// caps of 4, 16 and 64 equal in throughput and 256 worse in tail latency.
pub const DEFAULT_GROUP_COMMIT_MAX: usize = 16;

/// Default execution budget of one group commit. Every command of a batch is
/// acknowledged only after the whole batch commits. The budget is checked only
/// before a further command is admitted, never during one, so it does not
/// bound the latency batching adds to the first command: the worst case is
/// just under the budget plus the full runtime of the last admitted command
/// plus the `COMMIT`.
pub const DEFAULT_GROUP_COMMIT_BUDGET: Duration = Duration::from_millis(10);

/// A shared counter bounding how many tenant databases may be open at once.
/// Clones share the same budget, so one `OpenLimit` cloned into many
/// [`TenantDbOptions`] bounds a whole process (or pool).
#[derive(Debug, Clone)]
pub struct OpenLimit {
    inner: Arc<LimitInner>,
}

#[derive(Debug)]
struct LimitInner {
    max: usize,
    open: AtomicUsize,
}

impl OpenLimit {
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            inner: Arc::new(LimitInner {
                max,
                open: AtomicUsize::new(0),
            }),
        }
    }

    #[must_use]
    pub fn max(&self) -> usize {
        self.inner.max
    }

    /// Number of databases currently holding a slot.
    #[must_use]
    pub fn open(&self) -> usize {
        self.inner.open.load(Ordering::Acquire)
    }

    pub(crate) fn acquire(&self) -> Result<LimitSlot, TenantDbError> {
        let max = self.inner.max;
        self.inner
            .open
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .map_err(|_| TenantDbError::TooManyOpen { max })?;
        Ok(LimitSlot {
            inner: Arc::clone(&self.inner),
        })
    }
}

/// Releases its slot when the owner thread exits.
#[derive(Debug)]
pub(crate) struct LimitSlot {
    inner: Arc<LimitInner>,
}

impl Drop for LimitSlot {
    fn drop(&mut self) {
        self.inner.open.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Tuning for one tenant database.
#[derive(Debug, Clone)]
pub struct TenantDbOptions {
    /// Page cache size in KiB (`PRAGMA cache_size = -N`); memory per open tenant.
    pub cache_size_kib: u32,
    /// Engine-level busy wait per statement.
    pub busy_timeout: Duration,
    /// Retries of BEGIN/COMMIT after a busy or conflict result.
    pub busy_retries: u32,
    /// First retry delay; doubles per attempt up to `retry_max_delay`, plus jitter.
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    /// When set, opening migrates an older `schema_version` forward through
    /// `migrations` and fails unless it then holds exactly this version.
    pub expected_schema_version: Option<i64>,
    /// Forward steps applied on open to reach `expected_schema_version`.
    pub migrations: &'static [TenantMigration],
    /// Enforce foreign keys on the connection.
    pub foreign_keys: bool,
    /// An interactive transaction with no command for this long is rolled back
    /// and later use returns `TransactionTimedOut`.
    pub tx_idle_timeout: Duration,
    /// A gap between statements of one interactive transaction longer than
    /// this is logged at warn level and counted.
    pub tx_gap_warn: Duration,
    /// Read-only owner threads (each with its own connection) serving
    /// autocommit `query` and `TxMode::Read` transactions. 0 sends all reads
    /// through the writer thread.
    pub read_connections: usize,
    /// Most queued write-transaction commands the writer runs in one
    /// transaction with one `COMMIT` (group commit). 1 gives every command its
    /// own transaction. Values below 1 are treated as 1.
    pub group_commit_max: usize,
    /// Execution time after which the writer stops adding queued commands to
    /// the transaction it has open. Checked before each further command, so a
    /// batch can overrun it by one command.
    pub group_commit_budget: Duration,
    pub(crate) limit: OpenLimit,
}

impl Default for TenantDbOptions {
    fn default() -> Self {
        Self {
            cache_size_kib: 2048,
            busy_timeout: Duration::from_millis(500),
            busy_retries: 6,
            retry_base_delay: Duration::from_millis(2),
            retry_max_delay: Duration::from_millis(100),
            expected_schema_version: None,
            migrations: TENANT_MIGRATIONS,
            foreign_keys: true,
            tx_idle_timeout: Duration::from_secs(5),
            tx_gap_warn: Duration::from_millis(250),
            read_connections: 2,
            group_commit_max: DEFAULT_GROUP_COMMIT_MAX,
            group_commit_budget: DEFAULT_GROUP_COMMIT_BUDGET,
            limit: OpenLimit::new(DEFAULT_MAX_OPEN),
        }
    }
}

impl TenantDbOptions {
    /// Bound simultaneously open databases for these options and every clone
    /// of them (a fresh budget of `max`).
    #[must_use]
    pub fn with_max_open(mut self, max: usize) -> Self {
        self.limit = OpenLimit::new(max);
        self
    }

    /// Share an existing limiter with other options.
    #[must_use]
    pub fn with_open_limit(mut self, limit: OpenLimit) -> Self {
        self.limit = limit;
        self
    }

    #[must_use]
    pub fn with_cache_size_kib(mut self, kib: u32) -> Self {
        self.cache_size_kib = kib;
        self
    }

    #[must_use]
    pub fn with_expected_schema_version(mut self, version: i64) -> Self {
        self.expected_schema_version = Some(version);
        self
    }

    /// Replace the migration chain applied on open (default:
    /// [`TENANT_MIGRATIONS`]).
    #[must_use]
    pub fn with_migrations(mut self, migrations: &'static [TenantMigration]) -> Self {
        self.migrations = migrations;
        self
    }

    #[must_use]
    pub fn with_tx_idle_timeout(mut self, timeout: Duration) -> Self {
        self.tx_idle_timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_tx_gap_warn(mut self, threshold: Duration) -> Self {
        self.tx_gap_warn = threshold;
        self
    }

    #[must_use]
    pub fn with_read_connections(mut self, n: usize) -> Self {
        self.read_connections = n;
        self
    }

    /// Cap on write commands committed together; 1 disables group commit.
    #[must_use]
    pub fn with_group_commit_max(mut self, max: usize) -> Self {
        self.group_commit_max = max.max(1);
        self
    }

    #[must_use]
    pub fn with_group_commit_budget(mut self, budget: Duration) -> Self {
        self.group_commit_budget = budget;
        self
    }

    #[must_use]
    pub fn open_limit(&self) -> &OpenLimit {
        &self.limit
    }
}
