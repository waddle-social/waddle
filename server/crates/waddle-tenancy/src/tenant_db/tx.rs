//! Interactive transactions: the caller-side handle and the owner-side protocol.
//!
//! A transaction is one `BEGIN` .. `COMMIT` on the owner thread. Once the
//! owner thread starts it, it serves only that transaction's own command
//! channel until the transaction ends, so statements of different callers can
//! never interleave. The handle is the only way to send commands.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio::task::{self, Id};

use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::observe::{ConnRole, TxSite};
use crate::tenant_db::stmt_cache::Counts;
use crate::tenant_db::value::{Row, Value};

/// How a transaction begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxMode {
    /// `BEGIN IMMEDIATE`: takes the write lock at once; runs on the owner thread.
    Write,
    /// `BEGIN DEFERRED`: a read-only snapshot; runs on a read connection when
    /// the tenant has any, otherwise on the owner thread.
    Read,
}

/// Operational counters for interactive transactions, for auditing
/// non-database awaits inside transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TxStats {
    /// Gaps between statements (or between `begin` and the first statement)
    /// that exceeded the configured warning threshold.
    pub slow_gaps: u64,
    /// Transactions rolled back by the idle timeout.
    pub idle_timeouts: u64,
    /// `COMMIT`s the writer issued for batches of queued write commands
    /// (successful or not).
    pub commits: u64,
    /// Commands whose closure ran inside those batches, failed ones included.
    pub batch_members: u64,
    /// The largest batch so far.
    pub max_batch: u64,
}

/// Prepared-statement cache counters of one connection role, summed over the
/// tenant's connections of that role since the database was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StmtCacheRoleStats {
    pub hits: u64,
    pub fills: u64,
    pub first_use: u64,
    pub ineligible: u64,
    pub evictions: u64,
    pub clears: u64,
}

impl StmtCacheRoleStats {
    /// Every prepare, cached or not.
    #[must_use]
    pub fn prepares(&self) -> u64 {
        self.hits + self.fills + self.first_use + self.ineligible
    }
}

/// Statement cache counters for one tenant database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StmtCacheStats {
    pub writer: StmtCacheRoleStats,
    pub reader: StmtCacheRoleStats,
    /// Real schema changes the writer observed (the schema epoch moves).
    pub schema_epoch_changes: u64,
}

#[derive(Debug, Default)]
struct RoleCounters {
    hits: AtomicU64,
    fills: AtomicU64,
    first_use: AtomicU64,
    ineligible: AtomicU64,
    evictions: AtomicU64,
    clears: AtomicU64,
}

impl RoleCounters {
    fn snapshot(&self) -> StmtCacheRoleStats {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        StmtCacheRoleStats {
            hits: get(&self.hits),
            fills: get(&self.fills),
            first_use: get(&self.first_use),
            ineligible: get(&self.ineligible),
            evictions: get(&self.evictions),
            clears: get(&self.clears),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Stats {
    slow_gaps: AtomicU64,
    idle_timeouts: AtomicU64,
    commits: AtomicU64,
    batch_members: AtomicU64,
    max_batch: AtomicU64,
    writer_cache: RoleCounters,
    reader_cache: RoleCounters,
    epoch_changes: AtomicU64,
}

impl Stats {
    pub(crate) fn slow_gap(&self) {
        self.slow_gaps.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn idle_timeout(&self) {
        self.idle_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// One write batch ended with `members` closures run; `committed` says
    /// whether a `COMMIT` was issued for it.
    pub(crate) fn batch(&self, members: u64, committed: bool) {
        if committed {
            self.commits.fetch_add(1, Ordering::Relaxed);
        }
        self.batch_members.fetch_add(members, Ordering::Relaxed);
        self.max_batch.fetch_max(members, Ordering::Relaxed);
    }

    pub(crate) fn add_cache(&self, role: ConnRole, c: &Counts) {
        let r = match role {
            ConnRole::Writer => &self.writer_cache,
            ConnRole::Reader => &self.reader_cache,
        };
        r.hits.fetch_add(c.hits, Ordering::Relaxed);
        r.fills.fetch_add(c.fills, Ordering::Relaxed);
        r.first_use.fetch_add(c.first_use, Ordering::Relaxed);
        r.ineligible.fetch_add(c.ineligible, Ordering::Relaxed);
        r.evictions.fetch_add(c.evictions, Ordering::Relaxed);
        r.clears.fetch_add(c.clears, Ordering::Relaxed);
        self.epoch_changes
            .fetch_add(c.epoch_changes, Ordering::Relaxed);
    }

    pub(crate) fn cache_snapshot(&self) -> StmtCacheStats {
        StmtCacheStats {
            writer: self.writer_cache.snapshot(),
            reader: self.reader_cache.snapshot(),
            schema_epoch_changes: self.epoch_changes.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn snapshot(&self) -> TxStats {
        TxStats {
            slow_gaps: self.slow_gaps.load(Ordering::Relaxed),
            idle_timeouts: self.idle_timeouts.load(Ordering::Relaxed),
            commits: self.commits.load(Ordering::Relaxed),
            batch_members: self.batch_members.load(Ordering::Relaxed),
            max_batch: self.max_batch.load(Ordering::Relaxed),
        }
    }
}

/// Test-only fault injection, shared with the owner thread.
#[derive(Debug, Default)]
pub(crate) struct Faults {
    pub(crate) drop_next_commit_reply: AtomicBool,
    /// The next batch `COMMIT` is not issued: it fails as a refused commit
    /// would, and the transaction is rolled back.
    pub(crate) fail_next_batch_commit: AtomicBool,
    /// The next execution of this batch-savepoint statement fails (0: none,
    /// otherwise a [`SavepointStep`] code).
    pub(crate) fail_next_savepoint_step: AtomicU8,
    /// The injected savepoint failure also rolls the whole transaction back,
    /// as an engine abort would.
    pub(crate) savepoint_fault_ends_tx: AtomicBool,
}

/// The savepoint statements the writer issues around a batch member, for
/// fault injection in tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavepointStep {
    /// `SAVEPOINT` before a member's closure.
    Open = 1,
    /// `RELEASE` after a member's closure succeeded.
    Release = 2,
    /// `ROLLBACK TO` after a member's closure failed.
    RollbackTo = 3,
}

const TIMED_OUT: u8 = 1;
const ENDED: u8 = 2;

/// State shared by a handle and the owner thread serving it. The owner sets it
/// before dropping its command receiver, so a handle that finds its channel
/// dead can tell why.
#[derive(Debug, Default)]
pub(crate) struct TxShared {
    state: AtomicU8,
}

impl TxShared {
    pub(crate) fn timed_out(&self) {
        self.state.store(TIMED_OUT, Ordering::Release);
    }

    pub(crate) fn ended(&self) {
        self.state.store(ENDED, Ordering::Release);
    }

    fn is_timed_out(&self) -> bool {
        self.state.load(Ordering::Acquire) == TIMED_OUT
    }

    /// The error for a transaction whose owner is gone.
    fn lost(&self) -> TenantDbError {
        match self.state.load(Ordering::Acquire) {
            TIMED_OUT => TenantDbError::TransactionTimedOut,
            ENDED => TenantDbError::TransactionEnded,
            _ => TenantDbError::Closed,
        }
    }
}

pub(crate) type Reply<T> = oneshot::Sender<Result<T, TenantDbError>>;

pub(crate) enum TxCmd {
    Execute {
        sql: String,
        params: Vec<Value>,
        reply: Reply<u64>,
    },
    Query {
        sql: String,
        params: Vec<Value>,
        reply: Reply<Vec<Row>>,
    },
    Batch {
        sql: String,
        reply: Reply<()>,
    },
    Commit {
        reply: Reply<()>,
    },
    Rollback {
        reply: Reply<()>,
    },
}

/// A request for an owner or reader thread to start an interactive transaction.
pub(crate) struct BeginReq {
    pub(crate) mode: TxMode,
    pub(crate) shared: Arc<TxShared>,
    pub(crate) cmds: Receiver<TxCmd>,
    pub(crate) reply: Reply<()>,
    /// The call site that asked for the transaction.
    pub(crate) site: TxSite,
    /// When the request was queued, for the writer wait time.
    pub(crate) queued: std::time::Instant,
}

/// Marks the tasks that currently hold a write transaction on one tenant, so
/// a second `begin(Write)` from the same task fails instead of queueing behind
/// itself.
///
/// A task is identified by an explicit [`reentrancy_scope`] when one is
/// installed (a `tokio::task_local`), otherwise by its tokio task id. Spawned
/// tasks get a fresh identity and do not inherit their parent's.
#[derive(Debug, Default)]
pub(crate) struct WriteRegistry {
    holders: Mutex<HashSet<TaskKey>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TaskKey {
    Scope(u64),
    Task(Id),
}

tokio::task_local! {
    static SCOPE_KEY: u64;
}

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

/// Run `fut` with its own re-entrancy identity. Needed only where code runs
/// outside a spawned tokio task (for example directly under
/// `Runtime::block_on`); inside spawned tasks the task id is used.
pub async fn reentrancy_scope<F: Future>(fut: F) -> F::Output {
    SCOPE_KEY
        .scope(NEXT_SCOPE.fetch_add(1, Ordering::Relaxed), fut)
        .await
}

fn current_key() -> Option<TaskKey> {
    SCOPE_KEY
        .try_with(|k| TaskKey::Scope(*k))
        .ok()
        .or_else(|| task::try_id().map(TaskKey::Task))
}

impl WriteRegistry {
    fn holders(&self) -> std::sync::MutexGuard<'_, HashSet<TaskKey>> {
        // A poisoned registry may misreport reentrancy; fail-stop rather than
        // inspect the poisoned guard.
        self.holders
            .lock()
            .unwrap_or_else(|_poisoned| std::process::abort())
    }

    /// Fail if the current task already holds a write transaction here.
    pub(crate) fn check(&self) -> Result<(), TenantDbError> {
        match current_key() {
            Some(key) if self.holders().contains(&key) => Err(TenantDbError::ReentrantTransaction),
            _ => Ok(()),
        }
    }

    /// Mark the current task as a write holder until the guard drops.
    pub(crate) fn enter(self: &Arc<Self>) -> Result<Option<WriteGuard>, TenantDbError> {
        let Some(key) = current_key() else {
            return Ok(None);
        };
        if !self.holders().insert(key) {
            return Err(TenantDbError::ReentrantTransaction);
        }
        Ok(Some(WriteGuard {
            registry: Arc::clone(self),
            key,
        }))
    }
}

#[derive(Debug)]
pub(crate) struct WriteGuard {
    registry: Arc<WriteRegistry>,
    key: TaskKey,
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        self.registry.holders().remove(&self.key);
    }
}

/// Marks the handle tainted if the awaiting future is dropped mid-statement.
struct CancelGuard<'a> {
    tainted: &'a AtomicBool,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.tainted.store(true, Ordering::Release);
        }
    }
}

/// An open interactive transaction.
///
/// Statements run on the tenant's owner (or a read) thread, in order, with no
/// other caller's statements interleaved. The transaction rolls back if this
/// handle is dropped without [`commit`](Self::commit) or
/// [`rollback`](Self::rollback), if a statement future is cancelled, or if it
/// sits idle past the tenant's idle timeout.
///
/// Do not await anything slow (network, other tenants' databases, locks)
/// while a handle is open: the tenant's single writer is held for the whole
/// transaction. Gaps over the configured threshold are logged and counted.
#[derive(Debug)]
pub struct TenantTxHandle {
    cmds: Sender<TxCmd>,
    shared: Arc<TxShared>,
    mode: TxMode,
    tainted: AtomicBool,
    _write_guard: Option<WriteGuard>,
}

impl TenantTxHandle {
    pub(crate) fn new(
        cmds: Sender<TxCmd>,
        shared: Arc<TxShared>,
        mode: TxMode,
        write_guard: Option<WriteGuard>,
    ) -> Self {
        Self {
            cmds,
            shared,
            mode,
            tainted: AtomicBool::new(false),
            _write_guard: write_guard,
        }
    }

    /// The mode this transaction began with.
    #[must_use]
    pub fn mode(&self) -> TxMode {
        self.mode
    }

    /// Send one command and await its reply. If this future is dropped after
    /// the send, the statement may still run; the handle is then tainted and
    /// its next use rolls the transaction back.
    async fn call<T>(&mut self, make: impl FnOnce(Reply<T>) -> TxCmd) -> Result<T, TenantDbError> {
        if self.tainted.load(Ordering::Acquire) {
            let (reply, _rx) = oneshot::channel();
            let _ = self.cmds.send(TxCmd::Rollback { reply });
            return Err(TenantDbError::TransactionCancelled);
        }
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(make(reply))
            .map_err(|_| self.shared.lost())?;
        let mut guard = CancelGuard {
            tainted: &self.tainted,
            armed: true,
        };
        let received = rx.await;
        guard.armed = false;
        match received {
            Ok(result) => result,
            Err(_) => Err(self.shared.lost()),
        }
    }

    /// Execute a statement that returns no rows; returns rows changed.
    pub async fn execute(
        &mut self,
        sql: impl Into<String>,
        params: impl Into<Vec<Value>>,
    ) -> Result<u64, TenantDbError> {
        let (sql, params) = (sql.into(), params.into());
        self.call(move |reply| TxCmd::Execute { sql, params, reply })
            .await
    }

    /// Run a row-returning statement (`SELECT`, `... RETURNING`).
    pub async fn query(
        &mut self,
        sql: impl Into<String>,
        params: impl Into<Vec<Value>>,
    ) -> Result<Vec<Row>, TenantDbError> {
        let (sql, params) = (sql.into(), params.into());
        self.call(move |reply| TxCmd::Query { sql, params, reply })
            .await
    }

    /// Run several `;`-separated statements without parameters.
    pub async fn execute_batch(&mut self, sql: impl Into<String>) -> Result<(), TenantDbError> {
        let sql = sql.into();
        self.call(move |reply| TxCmd::Batch { sql, reply }).await
    }

    /// Commit. Once the command is sent it is committed even if this future is
    /// then dropped.
    ///
    /// Errors: [`TenantDbError::CommitOutcomeUnknown`] when the commit was
    /// sent but no reply arrived (the owner thread died or lost the reply):
    /// the data may or may not be durable, so a retrying caller must verify
    /// rather than assume. [`TenantDbError::TransactionTimedOut`] means the
    /// transaction had already been rolled back by the idle timeout. Any
    /// other error means the transaction was not committed.
    pub async fn commit(self) -> Result<(), TenantDbError> {
        if self.tainted.load(Ordering::Acquire) {
            let (reply, _rx) = oneshot::channel();
            let _ = self.cmds.send(TxCmd::Rollback { reply });
            return Err(TenantDbError::TransactionCancelled);
        }
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(TxCmd::Commit { reply })
            .map_err(|_| self.shared.lost())?;
        match rx.await {
            Ok(result) => result,
            Err(_) if self.shared.is_timed_out() => Err(TenantDbError::TransactionTimedOut),
            Err(_) => Err(TenantDbError::CommitOutcomeUnknown),
        }
    }

    /// Roll back. Succeeds if the transaction is already gone (timed out or
    /// ended), since the postcondition holds.
    pub async fn rollback(self) -> Result<(), TenantDbError> {
        let (reply, rx) = oneshot::channel();
        if self.cmds.send(TxCmd::Rollback { reply }).is_err() {
            return Ok(());
        }
        rx.await.unwrap_or(Ok(()))
    }
}
