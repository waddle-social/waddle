//! The owner thread: the only code that touches a `turso::Connection`.

use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use crate::tenant_db::blocking::block_on;
use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::observe::{
    report_stmt_cache, report_tx, ConnRole, StmtCacheReport, TxEnd, TxReport, TxSite,
};
use crate::tenant_db::options::{LimitSlot, TenantDbOptions};
use crate::tenant_db::stmt_cache::{self, Checkout, StmtCache, StmtClass, MAX_CACHED};
use crate::tenant_db::tx::{BeginReq, Faults, Reply, Stats, TxCmd, TxMode, TxShared};
use crate::tenant_db::tx_control::{ends_transaction, refused_in_closure, rolls_back_to_savepoint};
use crate::tenant_db::value::{Row, Value};
use crate::tenant_schema::{migration_chain, TenantMigration};

mod group_commit;

pub(crate) use group_commit::WriteCmd;

pub(crate) type Job = Box<dyn FnOnce(&mut Worker) + Send>;

pub(crate) enum Msg {
    Job(Job),
    /// A write-transaction closure, which the writer may run in one
    /// transaction with the write commands queued right behind it.
    Write(WriteCmd),
    Begin(BeginReq),
    Shutdown(oneshot::Sender<Result<(), TenantDbError>>),
}

struct RetryConfig {
    retries: u32,
    base: Duration,
    max: Duration,
}

pub(crate) struct Worker {
    conn: turso::Connection,
    // The database must outlive its connection.
    _db: turso::Database,
    path: PathBuf,
    retry: RetryConfig,
    poisoned: Option<String>,
    rng: u64,
    read_only: bool,
    idle_timeout: Duration,
    gap_warn: Duration,
    stats: Arc<Stats>,
    faults: Arc<Faults>,
    /// This connection's prepared statements (see `stmt_cache`).
    cache: RefCell<StmtCache<turso::Statement>>,
    schema_epoch: Arc<AtomicU64>,
    /// The schema cookie (`PRAGMA schema_version`) as of the last look.
    schema_cookie: Cell<Option<i64>>,
    /// Reused statement that reads the schema cookie.
    cookie_stmt: RefCell<Option<turso::Statement>>,
    /// The schema changed inside a transaction that has not ended yet.
    schema_dirty: Cell<bool>,
    group: group_commit::GroupCommit,
}

/// A statement checked out of the cache, or prepared for one execution.
struct Lease {
    stmt: turso::Statement,
    /// Check it back in after a clean run.
    keep: bool,
    epoch: u64,
}

/// Shared inputs for building any worker of one tenant.
pub(crate) struct WorkerShared {
    pub(crate) stats: Arc<Stats>,
    pub(crate) faults: Arc<Faults>,
    /// Bumped whenever a connection of this tenant changes the schema; keys
    /// the statement caches (see `stmt_cache`).
    pub(crate) schema_epoch: Arc<AtomicU64>,
}

/// Synchronous statement access inside a transaction closure. It runs on the
/// owner thread, between `BEGIN IMMEDIATE` and `COMMIT`.
///
/// The transaction belongs to the writer, not to the closure, and with group
/// commit other callers' work is in it. A closure therefore cannot end it:
/// `BEGIN`, `COMMIT`, `END`, `ROLLBACK` (but not `ROLLBACK TO`) and anything
/// naming the batch's own savepoint are refused before they run. The engine
/// can still end it (a runtime error outside a constraint rolls back the whole
/// transaction); after every statement the connection is checked, and once the
/// transaction is gone every statement fails with
/// [`TenantDbError::TransactionEnded`] without running, so a closure can never
/// run a statement in autocommit.
pub struct Tx<'a> {
    worker: &'a Worker,
    statements: &'a Cell<u64>,
    ended: bool,
}

impl<'a> Tx<'a> {
    fn new(worker: &'a Worker, statements: &'a Cell<u64>) -> Self {
        Self {
            worker,
            statements,
            ended: false,
        }
    }

    /// Refuse the statement before it runs: the transaction already ended, or
    /// the statement would end or tamper with it.
    fn admit(&mut self, sql: &str) -> Result<(), TenantDbError> {
        if self.ended || refused_in_closure(sql) {
            return Err(TenantDbError::TransactionEnded);
        }
        self.statements.set(self.statements.get() + 1);
        Ok(())
    }

    /// Check, after a statement, that the transaction is still open; if the
    /// engine ended it, the statement's own result is replaced by
    /// `TransactionEnded` and the transaction counts as ended.
    fn settled<T>(&mut self, result: Result<T, TenantDbError>) -> Result<T, TenantDbError> {
        if matches!(self.worker.conn.is_autocommit(), Ok(true)) {
            self.ended = true;
            return Err(TenantDbError::TransactionEnded);
        }
        result
    }

    /// Execute a statement that returns no rows; returns the rows changed.
    pub fn execute(
        &mut self,
        sql: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<u64, TenantDbError> {
        self.admit(sql)?;
        let result = self.worker.raw_execute(sql, &params.into());
        self.settled(result)
    }

    /// Run a row-returning statement (`SELECT`, `... RETURNING`).
    pub fn query(
        &mut self,
        sql: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<Vec<Row>, TenantDbError> {
        self.admit(sql)?;
        let result = self.worker.raw_query(sql, &params.into());
        self.settled(result)
    }

    /// Run several `;`-separated statements without parameters.
    pub fn execute_batch(&mut self, sql: &str) -> Result<(), TenantDbError> {
        self.admit(sql)?;
        let result = self.worker.raw_batch(sql);
        self.settled(result)
    }
}

fn to_turso_params(params: &[Value]) -> Vec<turso::Value> {
    params.iter().map(Value::to_turso).collect()
}

/// `ATTACH`/`DETACH` change what names resolve to without touching the main
/// database's schema cookie.
fn changes_attachments(sql: &str) -> bool {
    stmt_cache::head_is(sql, "ATTACH") || stmt_cache::head_is(sql, "DETACH")
}

/// Degradation is logged once per process, not once per tenant connection.
static WARNED_THRASH: AtomicBool = AtomicBool::new(false);
static WARNED_SCHEMA_CHURN: AtomicBool = AtomicBool::new(false);
static WARNED_COOKIE: AtomicBool = AtomicBool::new(false);
/// Evictions on one connection after which the working set is deemed larger
/// than the cache.
const THRASH_EVICTIONS: u64 = 4 * MAX_CACHED as u64;
/// Real schema changes on one connection after which schema churn is logged.
const SCHEMA_CHURN_CHANGES: u64 = 64;

fn path_str(path: &Path) -> Result<&str, TenantDbError> {
    path.to_str().ok_or_else(|| {
        TenantDbError::io(
            format!("tenant database path {} is not UTF-8", path.display()),
            std::io::Error::from(std::io::ErrorKind::InvalidInput),
        )
    })
}

/// A statement that holds a database thread this long delays everything
/// queued behind it; it is logged (#3312).
const SLOW_STATEMENT_WARN: Duration = Duration::from_millis(250);

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

impl Worker {
    /// Open the file, configure the connection and verify it is in autocommit.
    pub(crate) fn open(
        path: &Path,
        opts: &TenantDbOptions,
        shared: &WorkerShared,
    ) -> Result<Self, TenantDbError> {
        let db = block_on(turso::Builder::new_local(path_str(path)?).build())
            .map_err(|e| TenantDbError::from_turso(&e))?;
        let mut worker = Self::from_db(db, path, opts, shared, false)?;
        worker.pragma("journal_mode", "WAL")?;
        worker.pragma("foreign_keys", if opts.foreign_keys { "ON" } else { "OFF" })?;
        worker.pragma("cache_size", format!("-{}", opts.cache_size_kib))?;
        worker.keep_temp_storage_in_memory()?;
        worker.ensure_autocommit()?;
        if let Some(expected) = opts.expected_schema_version {
            worker.migrate_schema(expected, opts.migrations)?;
        }
        Ok(worker)
    }

    /// A read-only worker with its own connection to an already open database.
    pub(crate) fn open_reader(
        db: turso::Database,
        path: &Path,
        opts: &TenantDbOptions,
        shared: &WorkerShared,
    ) -> Result<Self, TenantDbError> {
        let mut worker = Self::from_db(db, path, opts, shared, true)?;
        worker.pragma("query_only", 1)?;
        worker.pragma("cache_size", format!("-{}", opts.cache_size_kib))?;
        worker.keep_temp_storage_in_memory()?;
        worker.ensure_autocommit()?;
        Ok(worker)
    }

    pub(crate) fn database(&self) -> turso::Database {
        self._db.clone()
    }

    fn from_db(
        db: turso::Database,
        path: &Path,
        opts: &TenantDbOptions,
        shared: &WorkerShared,
        read_only: bool,
    ) -> Result<Self, TenantDbError> {
        let conn = db.connect().map_err(|e| TenantDbError::from_turso(&e))?;
        conn.busy_timeout(opts.busy_timeout)
            .map_err(|e| TenantDbError::from_turso(&e))?;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
        Ok(Self {
            conn,
            _db: db,
            path: path.to_path_buf(),
            retry: RetryConfig {
                retries: opts.busy_retries,
                base: opts.retry_base_delay,
                max: opts.retry_max_delay,
            },
            poisoned: None,
            rng: seed | 1,
            read_only,
            idle_timeout: opts.tx_idle_timeout,
            gap_warn: opts.tx_gap_warn,
            stats: Arc::clone(&shared.stats),
            faults: Arc::clone(&shared.faults),
            cache: RefCell::new(StmtCache::default()),
            schema_epoch: Arc::clone(&shared.schema_epoch),
            schema_cookie: Cell::new(None),
            cookie_stmt: RefCell::new(None),
            schema_dirty: Cell::new(false),
            group: group_commit::GroupCommit::from_options(opts),
        })
    }

    /// Roll back whatever is open and verify autocommit; poison on failure.
    fn rollback(&mut self) {
        let _ = self.restore_autocommit();
    }

    fn begin_tx(&mut self, mode: TxMode) -> Result<(), TenantDbError> {
        self.check_poisoned()?;
        self.ensure_autocommit()?;
        match mode {
            TxMode::Write => self.retrying("BEGIN IMMEDIATE"),
            TxMode::Read => self.retrying("BEGIN DEFERRED"),
        }
    }

    /// Start an interactive transaction and serve only its command channel
    /// until it commits, rolls back, is abandoned or goes idle.
    pub(crate) fn serve_begin(&mut self, req: BeginReq) {
        let BeginReq {
            mode,
            shared,
            cmds,
            reply,
            site,
            queued,
        } = req;
        if reply.is_closed() {
            shared.ended();
            return;
        }
        let write = mode == TxMode::Write;
        let begun = self.begin_tx(mode);
        let acquired = Instant::now();
        let wait = acquired.saturating_duration_since(queued);
        let mut report = TxReport {
            site,
            wait,
            hold: Duration::ZERO,
            statements: 0,
            max_gap: Duration::ZERO,
            end: TxEnd::BeginFailed,
        };
        if let Err(e) = begun {
            shared.ended();
            let _ = reply.send(Err(e));
            if write {
                report_tx(&report);
            }
            return;
        }
        if reply.send(Ok(())).is_err() {
            self.rollback();
            shared.ended();
            report.end = TxEnd::Drop;
            report.hold = acquired.elapsed();
            if write {
                report_tx(&report);
            }
            return;
        }
        self.drive_tx(&shared, &cmds, &mut report);
        self.flush_schema_epoch();
        self.flush_cache_stats();
        if write {
            report.hold = acquired.elapsed();
            report_tx(&report);
        }
    }

    /// Serve one transaction's commands; records the end reason, statement
    /// count and largest gap in `report`.
    fn drive_tx(&mut self, shared: &TxShared, cmds: &Receiver<TxCmd>, report: &mut TxReport) {
        let mut last = Instant::now();
        loop {
            let remaining = self.idle_timeout.saturating_sub(last.elapsed());
            let cmd = match cmds.recv_timeout(remaining) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => {
                    self.rollback();
                    shared.timed_out();
                    self.stats.idle_timeout();
                    tracing::warn!(
                        path = %self.path.display(),
                        idle_ms = millis(self.idle_timeout),
                        "tenant db transaction idle timeout; rolled back"
                    );
                    report.max_gap = report.max_gap.max(self.idle_timeout);
                    report.end = TxEnd::IdleTimeout;
                    return;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.rollback();
                    shared.ended();
                    report.max_gap = report.max_gap.max(last.elapsed());
                    report.end = TxEnd::Drop;
                    return;
                }
            };
            let gap = last.elapsed();
            report.max_gap = report.max_gap.max(gap);
            if gap > self.gap_warn {
                self.stats.slow_gap();
                tracing::warn!(
                    path = %self.path.display(),
                    gap_ms = millis(gap),
                    threshold_ms = millis(self.gap_warn),
                    "tenant db transaction idle between statements; non-database await inside the transaction?"
                );
            }
            if !matches!(cmd, TxCmd::Commit { .. } | TxCmd::Rollback { .. }) {
                report.statements += 1;
            }
            if let Some(end) = self.run_cmd(cmd, shared) {
                report.end = end;
                return;
            }
            last = Instant::now();
        }
    }

    /// Run one command; `Some` with the end reason when the transaction has ended.
    fn run_cmd(&mut self, cmd: TxCmd, shared: &TxShared) -> Option<TxEnd> {
        match cmd {
            TxCmd::Execute { sql, params, reply } => {
                if reply.is_closed() {
                    return None;
                }
                let result = self.raw_execute(&sql, &params);
                self.finish_statement(result, reply, shared)
            }
            TxCmd::Query { sql, params, reply } => {
                if reply.is_closed() {
                    return None;
                }
                let result = self.raw_query(&sql, &params);
                self.finish_statement(result, reply, shared)
            }
            TxCmd::Batch { sql, reply } => {
                if reply.is_closed() {
                    return None;
                }
                let result = self.raw_batch(&sql);
                self.finish_statement(result, reply, shared)
            }
            TxCmd::Commit { reply } => {
                let result = self.retrying("COMMIT");
                let end = if result.is_ok() {
                    TxEnd::Commit
                } else {
                    TxEnd::Failed
                };
                if result.is_err() {
                    self.rollback();
                }
                self.flush_schema_epoch();
                self.flush_cache_stats();
                shared.ended();
                if self
                    .faults
                    .drop_next_commit_reply
                    .swap(false, Ordering::AcqRel)
                {
                    drop(reply);
                } else {
                    let _ = reply.send(result);
                }
                Some(end)
            }
            TxCmd::Rollback { reply } => {
                self.rollback();
                self.flush_cache_stats();
                shared.ended();
                let _ = reply.send(Ok(()));
                Some(TxEnd::Rollback)
            }
        }
    }

    /// Reply to a statement. If the engine ended the transaction on its own
    /// (so later statements would autocommit), stop serving it.
    fn finish_statement<T>(
        &mut self,
        mut result: Result<T, TenantDbError>,
        reply: Reply<T>,
        shared: &TxShared,
    ) -> Option<TxEnd> {
        let ended = matches!(self.conn.is_autocommit(), Ok(true));
        if ended {
            if result.is_ok() {
                result = Err(TenantDbError::TransactionEnded);
            }
            shared.ended();
        }
        let _ = reply.send(result);
        ended.then_some(TxEnd::Failed)
    }

    /// Ephemeral tables and indexes (IN lists, DISTINCT, sorts, two-pass
    /// updates) otherwise each create and delete a directory and a file under
    /// `TMPDIR`: several per message on the write path, contended across every
    /// tenant's threads in one directory. They are small and short-lived, so
    /// they stay in memory.
    fn keep_temp_storage_in_memory(&self) -> Result<(), TenantDbError> {
        self.pragma("temp_store", "MEMORY")
    }

    fn pragma(&self, name: &str, value: impl std::fmt::Display) -> Result<(), TenantDbError> {
        block_on(self.conn.pragma_update(name, value))
            .map(|_| ())
            .map_err(|e| TenantDbError::from_turso(&e))
    }

    /// Warn when one statement holds this thread past the threshold. Bound
    /// parameters are never logged, and the SQL is cut to its head.
    fn warn_if_slow(&self, started: Instant, sql: &str) {
        let took = started.elapsed();
        if took >= SLOW_STATEMENT_WARN {
            let head: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            let head: String = head.chars().take(120).collect();
            tracing::warn!(
                path = %self.path.display(),
                took_ms = millis(took),
                threshold_ms = millis(SLOW_STATEMENT_WARN),
                sql = %head,
                "tenant db statement held its thread past the threshold"
            );
        }
    }

    fn role(&self) -> ConnRole {
        if self.read_only {
            ConnRole::Reader
        } else {
            ConnRole::Writer
        }
    }

    /// A statement for one execution: a cached one when this connection has
    /// it, otherwise freshly prepared.
    async fn lease(&self, sql: &str) -> Result<Lease, turso::Error> {
        let epoch = self.schema_epoch.load(Ordering::Acquire);
        let checkout = self.cache.borrow_mut().checkout(sql, epoch);
        match checkout {
            Checkout::Hit(stmt) => Ok(Lease {
                stmt,
                keep: true,
                epoch,
            }),
            Checkout::Admit => Ok(Lease {
                stmt: self.conn.prepare(sql).await?,
                keep: true,
                epoch,
            }),
            Checkout::Skip => Ok(Lease {
                stmt: self.conn.prepare(sql).await?,
                keep: false,
                epoch,
            }),
        }
    }

    /// Finish with a leased statement. Only one that ran cleanly to completion
    /// and resets cleanly goes back to the cache; anything else is dropped.
    fn release(&self, lease: Lease, clean: bool, sql: &str) {
        if lease.keep && clean && lease.stmt.reset().is_ok() {
            self.cache
                .borrow_mut()
                .checkin(sql, lease.stmt, lease.epoch);
        }
    }

    /// The schema cookie, or `None` if it cannot be read.
    fn read_schema_cookie(&self) -> Option<i64> {
        let cached = self.cookie_stmt.borrow_mut().take();
        let read = block_on(async {
            let mut stmt = match cached {
                Some(stmt) => stmt,
                None => self.conn.prepare("PRAGMA schema_version").await?,
            };
            let value = {
                let mut rows = stmt.query(()).await?;
                let mut value = None;
                while let Some(row) = rows.next().await? {
                    if let turso::Value::Integer(v) = row.get_value(0)? {
                        value = Some(v);
                    }
                }
                value
            };
            Ok::<_, turso::Error>((stmt, value))
        });
        let (stmt, value) = read.ok()?;
        if stmt.reset().is_ok() {
            *self.cookie_stmt.borrow_mut() = Some(stmt);
        }
        value
    }

    /// Know the cookie before a statement that might change it.
    fn schema_baseline(&self) {
        if self.schema_cookie.get().is_none() {
            self.schema_cookie.set(self.read_schema_cookie());
        }
    }

    fn bump_schema_epoch(&self) {
        self.schema_epoch.fetch_add(1, Ordering::AcqRel);
        self.cache.borrow_mut().note_epoch_change();
    }

    /// After a statement that might have changed the schema (DDL, a batch,
    /// anything unrecognised): ask the database. The schema cookie is bumped
    /// by every real schema change (CREATE, DROP, ALTER, index create and
    /// drop, ANALYZE) and by nothing else, so an idempotent `CREATE ... IF
    /// NOT EXISTS` that finds its object leaves it alone and the epoch, which
    /// keys every statement cache of the tenant, stays put.
    ///
    /// Inside a transaction the change is visible to this connection at once
    /// but to the others only at commit, so the epoch moves again when the
    /// transaction ends ([`Worker::flush_schema_epoch`]).
    fn schema_check(&self, force: bool) {
        let now = self.read_schema_cookie();
        let changed = force || now.is_none() || now != self.schema_cookie.get();
        if now.is_none() && !WARNED_COOKIE.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                path = %self.path.display(),
                "tenant db schema cookie unreadable; statement caches are flushed after every schema-class statement"
            );
        }
        self.schema_cookie.set(now);
        if changed {
            self.bump_schema_epoch();
            if !matches!(self.conn.is_autocommit(), Ok(true)) {
                self.schema_dirty.set(true);
            }
        }
    }

    /// The transaction that changed the schema ended (commit publishes the
    /// change to the other connections, rollback reverts it): move the epoch
    /// once more and re-read the cookie. Does nothing while a transaction is
    /// still open, e.g. after a failed `COMMIT` that will be retried.
    fn flush_schema_epoch(&self) {
        if !self.schema_dirty.get() || !matches!(self.conn.is_autocommit(), Ok(true)) {
            return;
        }
        self.schema_dirty.set(false);
        self.schema_cookie.set(self.read_schema_cookie());
        self.bump_schema_epoch();
    }

    /// `ROLLBACK TO` inside a transaction that changed the schema may undo
    /// that change without the cookie showing it.
    fn schema_rolled_back_to(&self) {
        if self.schema_dirty.get() {
            self.schema_cookie.set(self.read_schema_cookie());
            self.bump_schema_epoch();
        }
    }

    /// Publish the statement cache counters accumulated since the last call
    /// and log the first time this process sees the cache degrade.
    fn flush_cache_stats(&self) {
        let (counts, evictions, changes) = {
            let mut cache = self.cache.borrow_mut();
            (
                cache.take_counts(),
                cache.evictions_total(),
                cache.epoch_changes_total(),
            )
        };
        if counts.is_empty() {
            return;
        }
        let role = self.role();
        self.stats.add_cache(role, &counts);
        report_stmt_cache(&StmtCacheReport {
            role,
            hits: counts.hits,
            fills: counts.fills,
            first_use: counts.first_use,
            ineligible: counts.ineligible,
            evictions: counts.evictions,
            clears: counts.clears,
            schema_epoch_changes: counts.epoch_changes,
        });
        if evictions >= THRASH_EVICTIONS && !WARNED_THRASH.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                path = %self.path.display(),
                role = ?role,
                evictions,
                capacity = MAX_CACHED,
                "tenant db statement cache is thrashing: the working set of statements exceeds its capacity"
            );
        }
        if changes >= SCHEMA_CHURN_CHANGES && !WARNED_SCHEMA_CHURN.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                path = %self.path.display(),
                schema_changes = changes,
                "tenant db schema changed repeatedly on one connection; statement caches are flushed each time"
            );
        }
    }

    fn raw_execute(&self, sql: &str, params: &[Value]) -> Result<u64, TenantDbError> {
        let class = stmt_cache::classify(sql);
        let watch = class == StmtClass::Other;
        if watch {
            self.schema_baseline();
        }
        let started = Instant::now();
        let result = block_on(async {
            let mut lease = self.lease(sql).await?;
            let r = lease.stmt.execute(to_turso_params(params)).await;
            self.release(lease, r.is_ok(), sql);
            r
        })
        .map_err(|e| TenantDbError::from_turso(&e));
        if watch {
            self.schema_check(changes_attachments(sql));
        } else if class == StmtClass::TxControl {
            if ends_transaction(sql) {
                self.flush_schema_epoch();
            } else if rolls_back_to_savepoint(sql) {
                self.schema_rolled_back_to();
            }
        }
        self.warn_if_slow(started, sql);
        result
    }

    fn raw_batch(&self, sql: &str) -> Result<(), TenantDbError> {
        // Batches are never cached and are used for DDL (migrations).
        self.schema_baseline();
        let started = Instant::now();
        let result =
            block_on(self.conn.execute_batch(sql)).map_err(|e| TenantDbError::from_turso(&e));
        self.schema_check(false);
        self.warn_if_slow(started, sql);
        result
    }

    fn raw_query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, TenantDbError> {
        let watch = stmt_cache::classify(sql) == StmtClass::Other;
        if watch {
            self.schema_baseline();
        }
        let started = Instant::now();
        let result = self.raw_query_inner(sql, params);
        if watch {
            self.schema_check(changes_attachments(sql));
        }
        self.warn_if_slow(started, sql);
        result
    }

    fn raw_query_inner(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, TenantDbError> {
        block_on(async {
            let mut lease = self
                .lease(sql)
                .await
                .map_err(|e| TenantDbError::from_turso(&e))?;
            let out = Self::collect_rows(&mut lease.stmt, params).await;
            self.release(lease, out.is_ok(), sql);
            out
        })
    }

    async fn collect_rows(
        stmt: &mut turso::Statement,
        params: &[Value],
    ) -> Result<Vec<Row>, TenantDbError> {
        let mut rows = stmt
            .query(to_turso_params(params))
            .await
            .map_err(|e| TenantDbError::from_turso(&e))?;
        let columns: Arc<[String]> = rows.column_names().into();
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| TenantDbError::from_turso(&e))?
        {
            let mut values = Vec::with_capacity(columns.len());
            for idx in 0..columns.len() {
                let v = row
                    .get_value(idx)
                    .map_err(|e| TenantDbError::from_turso(&e))?;
                values.push(Value::from_turso(v));
            }
            out.push(Row::new(Arc::clone(&columns), values));
        }
        Ok(out)
    }

    fn poison(&mut self, why: impl Into<String>) -> TenantDbError {
        let why = why.into();
        self.poisoned = Some(why.clone());
        TenantDbError::Poisoned(why)
    }

    fn check_poisoned(&self) -> Result<(), TenantDbError> {
        match &self.poisoned {
            Some(why) => Err(TenantDbError::Poisoned(why.clone())),
            None => Ok(()),
        }
    }

    /// Invariant: between requests the connection is in autocommit. If a
    /// transaction is somehow open, warn and roll it back; if that fails,
    /// poison.
    pub(crate) fn ensure_autocommit(&mut self) -> Result<(), TenantDbError> {
        if matches!(self.conn.is_autocommit(), Ok(false)) {
            tracing::warn!(path = %self.path.display(), "tenant db connection left in a transaction; rolling back");
        }
        self.restore_autocommit()
    }

    /// Roll back the transaction this thread is ending on purpose (its
    /// closure failed or panicked, or its `COMMIT` failed) and verify
    /// autocommit; poison on failure. Unlike [`Self::ensure_autocommit`] an
    /// open transaction is expected here, so nothing is logged.
    fn restore_autocommit(&mut self) -> Result<(), TenantDbError> {
        match self.conn.is_autocommit() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => return Err(self.poison(format!("autocommit probe failed: {e}"))),
        }
        let rolled_back = block_on(self.conn.execute("ROLLBACK", ()));
        self.flush_schema_epoch();
        if let Err(e) = rolled_back {
            return Err(self.poison(format!("rollback failed: {e}")));
        }
        match self.conn.is_autocommit() {
            Ok(true) => Ok(()),
            _ => Err(self.poison("connection still in a transaction after rollback")),
        }
    }

    fn next_jitter(&mut self, bound: u64) -> u64 {
        // xorshift64; jitter needs spread, not quality.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x % bound.max(1)
    }

    /// Run a transaction-control statement, retrying busy/conflict results
    /// with exponential backoff and jitter.
    fn retrying(&mut self, sql: &str) -> Result<(), TenantDbError> {
        let mut attempt = 0u32;
        loop {
            match self.raw_execute(sql, &[]) {
                Ok(_) => return Ok(()),
                Err(e) if e.is_retryable() && attempt < self.retry.retries => {
                    let exp = self
                        .retry
                        .base
                        .saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
                        .min(self.retry.max);
                    let half = u64::try_from(exp.as_micros() / 2).unwrap_or(u64::MAX);
                    let delay = Duration::from_micros(half + self.next_jitter(half + 1));
                    attempt += 1;
                    thread::sleep(delay);
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64, TenantDbError> {
        self.check_poisoned()?;
        self.ensure_autocommit()?;
        let result = self.raw_execute(sql, params);
        self.ensure_autocommit()?;
        self.flush_schema_epoch();
        self.flush_cache_stats();
        result
    }

    pub(crate) fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>, TenantDbError> {
        self.check_poisoned()?;
        self.ensure_autocommit()?;
        let result = self.raw_query(sql, params);
        self.ensure_autocommit()?;
        self.flush_schema_epoch();
        self.flush_cache_stats();
        result
    }

    /// Run the whole transaction on this thread: BEGIN IMMEDIATE, the closure,
    /// COMMIT. Any error or panic rolls back.
    pub(crate) fn run_tx<T, E, F>(&mut self, f: F) -> Result<T, E>
    where
        E: From<TenantDbError>,
        F: FnOnce(&mut Tx<'_>) -> Result<T, E>,
    {
        self.run_tx_reported(None, f)
    }

    /// [`Worker::run_tx`], reporting the transaction as a write transaction
    /// (wait, hold, statements, how it ended) against `site`, given with the
    /// instant the caller queued it.
    pub(crate) fn run_tx_reported<T, E, F>(
        &mut self,
        site: Option<(TxSite, Instant)>,
        f: F,
    ) -> Result<T, E>
    where
        E: From<TenantDbError>,
        F: FnOnce(&mut Tx<'_>) -> Result<T, E>,
    {
        let mut report = site.map(|(site, queued)| TxReport {
            site,
            wait: Instant::now().saturating_duration_since(queued),
            hold: Duration::ZERO,
            statements: 0,
            max_gap: Duration::ZERO,
            end: TxEnd::BeginFailed,
        });
        let begun = self
            .check_poisoned()
            .and_then(|()| self.ensure_autocommit())
            .and_then(|()| self.retrying("BEGIN IMMEDIATE"));
        let acquired = Instant::now();
        if let Some((report, (_, queued))) = report.as_mut().zip(site) {
            report.wait = acquired.saturating_duration_since(queued);
        }
        if let Err(e) = begun {
            if let Some(report) = &report {
                report_tx(report);
            }
            return Err(e.into());
        }
        let statements = Cell::new(0);
        let outcome = catch_unwind(AssertUnwindSafe(|| f(&mut Tx::new(&*self, &statements))));
        let (result, end) = match outcome {
            Ok(Ok(value)) => {
                if matches!(self.conn.is_autocommit(), Ok(true)) {
                    (Err(TenantDbError::TransactionEnded.into()), TxEnd::Failed)
                } else {
                    match self.retrying("COMMIT") {
                        Ok(()) => (Ok(value), TxEnd::Commit),
                        Err(e) => {
                            let restored = self.restore_autocommit();
                            (Err(restored.err().unwrap_or(e).into()), TxEnd::Failed)
                        }
                    }
                }
            }
            Ok(Err(e)) => match self.restore_autocommit() {
                Ok(()) => (Err(e), TxEnd::Rollback),
                Err(poisoned) => (Err(poisoned.into()), TxEnd::Rollback),
            },
            Err(payload) => {
                let message = panic_message(payload.as_ref());
                let error = self
                    .restore_autocommit()
                    .err()
                    .unwrap_or(TenantDbError::Panicked(message));
                (Err(error.into()), TxEnd::Rollback)
            }
        };
        self.flush_schema_epoch();
        self.flush_cache_stats();
        if let Some(mut report) = report {
            report.hold = acquired.elapsed();
            report.statements = statements.get();
            report.end = end;
            report_tx(&report);
        }
        result
    }

    pub(crate) fn check_schema_version(&mut self, expected: i64) -> Result<(), TenantDbError> {
        let found = self.read_schema_version()?;
        if found == Some(expected) {
            Ok(())
        } else {
            Err(TenantDbError::SchemaVersion {
                path: self.path.clone(),
                expected,
                found,
            })
        }
    }

    /// Bring an older database forward to `expected` through `migrations`,
    /// one write transaction per step, then verify the version. A missing
    /// version, a newer one or a gap in the chain refuses without writing.
    pub(crate) fn migrate_schema(
        &mut self,
        expected: i64,
        migrations: &[TenantMigration],
    ) -> Result<(), TenantDbError> {
        let found = self.read_schema_version()?;
        let chain = match found {
            Some(current) if current < expected => migration_chain(migrations, current, expected),
            _ => None,
        };
        let Some(chain) = chain else {
            return self.check_schema_version(expected);
        };
        for step in chain {
            let path = self.path.clone();
            let applied = self.run_tx(|tx| {
                // Another owner of the file may have migrated it since the
                // version was read; the write lock makes this read current.
                let rows = tx.query(
                    "SELECT version FROM schema_version WHERE singleton = 1",
                    Vec::<Value>::new(),
                )?;
                let current = rows.first().map(|r| r.i64(0)).transpose()?;
                match current {
                    Some(v) if v == step.from => {}
                    Some(v) if v >= step.to => return Ok(false),
                    _ => {
                        return Err(TenantDbError::SchemaVersion {
                            path,
                            expected,
                            found: current,
                        })
                    }
                }
                tx.execute_batch(step.sql)?;
                tx.execute(
                    "UPDATE schema_version SET version = ?1 WHERE singleton = 1",
                    vec![Value::Integer(step.to)],
                )?;
                Ok(true)
            })?;
            if applied {
                tracing::info!(
                    path = %self.path.display(),
                    from = step.from,
                    to = step.to,
                    "migrated tenant database schema"
                );
            }
        }
        self.check_schema_version(expected)
    }

    fn read_schema_version(&mut self) -> Result<Option<i64>, TenantDbError> {
        let tables = self.query(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
            &[],
        )?;
        if tables.first().map(|r| r.i64(0)).transpose()?.unwrap_or(0) == 0 {
            return Ok(None);
        }
        let rows = self.query(
            "SELECT version FROM schema_version WHERE singleton = 1",
            &[],
        )?;
        rows.first().map(|r| r.i64(0)).transpose()
    }

    pub(crate) fn checkpoint(&mut self) -> Result<(), TenantDbError> {
        self.ensure_autocommit()?;
        self.pragma("wal_checkpoint", "TRUNCATE")
    }
}

/// Thread body: serve requests until the channel closes or a shutdown arrives,
/// then checkpoint.
pub(crate) fn serve(mut worker: Worker, mut rx: UnboundedReceiver<Msg>, _slot: Option<LimitSlot>) {
    // The message that ended a write batch; served before reading further.
    let mut carried: Option<Msg> = None;
    while let Some(msg) = carried.take().or_else(|| rx.blocking_recv()) {
        match msg {
            Msg::Job(job) => {
                job(&mut worker);
                worker.flush_cache_stats();
            }
            Msg::Write(first) => carried = worker.serve_write_batch(first, &mut rx),
            Msg::Begin(req) => worker.serve_begin(req),
            Msg::Shutdown(reply) => {
                let result = if worker.read_only {
                    Ok(())
                } else {
                    worker.checkpoint()
                };
                let _ = reply.send(result);
                return;
            }
        }
    }
    if worker.read_only {
        return;
    }
    if let Err(e) = worker.checkpoint() {
        tracing::warn!(path = %worker.path.display(), error = %e, "tenant db checkpoint on shutdown failed");
    }
}
