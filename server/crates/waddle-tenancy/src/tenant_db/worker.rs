//! The owner thread: the only code that touches a `turso::Connection`.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use crate::tenant_db::blocking::block_on;
use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::options::{LimitSlot, TenantDbOptions};
use crate::tenant_db::value::{Row, Value};

pub(crate) type Job = Box<dyn FnOnce(&mut Worker) + Send>;

pub(crate) enum Msg {
    Job(Job),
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
}

/// Synchronous statement access inside a transaction closure. It runs on the
/// owner thread, between `BEGIN IMMEDIATE` and `COMMIT`.
pub struct Tx<'a> {
    worker: &'a Worker,
}

impl Tx<'_> {
    /// Execute a statement that returns no rows; returns the rows changed.
    pub fn execute(
        &mut self,
        sql: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<u64, TenantDbError> {
        self.worker.raw_execute(sql, &params.into())
    }

    /// Run a row-returning statement (`SELECT`, `... RETURNING`).
    pub fn query(
        &mut self,
        sql: &str,
        params: impl Into<Vec<Value>>,
    ) -> Result<Vec<Row>, TenantDbError> {
        self.worker.raw_query(sql, &params.into())
    }

    /// Run several `;`-separated statements without parameters.
    pub fn execute_batch(&mut self, sql: &str) -> Result<(), TenantDbError> {
        self.worker.raw_batch(sql)
    }
}

fn to_turso_params(params: &[Value]) -> Vec<turso::Value> {
    params.iter().map(Value::to_turso).collect()
}

fn path_str(path: &Path) -> Result<&str, TenantDbError> {
    path.to_str().ok_or_else(|| {
        TenantDbError::io(
            format!("tenant database path {} is not UTF-8", path.display()),
            std::io::Error::from(std::io::ErrorKind::InvalidInput),
        )
    })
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
    pub(crate) fn open(path: &Path, opts: &TenantDbOptions) -> Result<Self, TenantDbError> {
        let db = block_on(turso::Builder::new_local(path_str(path)?).build())
            .map_err(|e| TenantDbError::from_turso(&e))?;
        let conn = db.connect().map_err(|e| TenantDbError::from_turso(&e))?;
        conn.busy_timeout(opts.busy_timeout)
            .map_err(|e| TenantDbError::from_turso(&e))?;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
        let mut worker = Self {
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
        };
        worker.pragma("journal_mode", "WAL")?;
        worker.pragma("foreign_keys", if opts.foreign_keys { "ON" } else { "OFF" })?;
        worker.pragma("cache_size", format!("-{}", opts.cache_size_kib))?;
        worker.ensure_autocommit()?;
        if let Some(expected) = opts.expected_schema_version {
            worker.check_schema_version(expected)?;
        }
        Ok(worker)
    }

    fn pragma(&self, name: &str, value: impl std::fmt::Display) -> Result<(), TenantDbError> {
        block_on(self.conn.pragma_update(name, value))
            .map(|_| ())
            .map_err(|e| TenantDbError::from_turso(&e))
    }

    fn raw_execute(&self, sql: &str, params: &[Value]) -> Result<u64, TenantDbError> {
        block_on(self.conn.execute(sql, to_turso_params(params)))
            .map_err(|e| TenantDbError::from_turso(&e))
    }

    fn raw_batch(&self, sql: &str) -> Result<(), TenantDbError> {
        block_on(self.conn.execute_batch(sql)).map_err(|e| TenantDbError::from_turso(&e))
    }

    fn raw_query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, TenantDbError> {
        block_on(async {
            let mut rows = self
                .conn
                .query(sql, to_turso_params(params))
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
        })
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
    /// transaction is somehow open, roll it back; if that fails, poison.
    pub(crate) fn ensure_autocommit(&mut self) -> Result<(), TenantDbError> {
        match self.conn.is_autocommit() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => return Err(self.poison(format!("autocommit probe failed: {e}"))),
        }
        tracing::warn!(path = %self.path.display(), "tenant db connection left in a transaction; rolling back");
        if let Err(e) = block_on(self.conn.execute("ROLLBACK", ())) {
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
        result
    }

    pub(crate) fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>, TenantDbError> {
        self.check_poisoned()?;
        self.ensure_autocommit()?;
        let result = self.raw_query(sql, params);
        self.ensure_autocommit()?;
        result
    }

    /// Run the whole transaction on this thread: BEGIN IMMEDIATE, the closure,
    /// COMMIT. Any error or panic rolls back.
    pub(crate) fn run_tx<T, E, F>(&mut self, f: F) -> Result<T, E>
    where
        E: From<TenantDbError>,
        F: FnOnce(&mut Tx<'_>) -> Result<T, E>,
    {
        self.check_poisoned()?;
        self.ensure_autocommit()?;
        self.retrying("BEGIN IMMEDIATE")?;
        let outcome = catch_unwind(AssertUnwindSafe(|| f(&mut Tx { worker: &*self })));
        match outcome {
            Ok(Ok(value)) => {
                if matches!(self.conn.is_autocommit(), Ok(true)) {
                    return Err(TenantDbError::TransactionEnded.into());
                }
                match self.retrying("COMMIT") {
                    Ok(()) => Ok(value),
                    Err(e) => {
                        self.ensure_autocommit()?;
                        Err(e.into())
                    }
                }
            }
            Ok(Err(e)) => {
                self.ensure_autocommit()?;
                Err(e)
            }
            Err(payload) => {
                self.ensure_autocommit()?;
                Err(TenantDbError::Panicked(panic_message(payload.as_ref())).into())
            }
        }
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
pub(crate) fn serve(mut worker: Worker, mut rx: UnboundedReceiver<Msg>, _slot: LimitSlot) {
    while let Some(msg) = rx.blocking_recv() {
        match msg {
            Msg::Job(job) => job(&mut worker),
            Msg::Shutdown(reply) => {
                let result = worker.checkpoint();
                let _ = reply.send(result);
                return;
            }
        }
    }
    if let Err(e) = worker.checkpoint() {
        tracing::warn!(path = %worker.path.display(), error = %e, "tenant db checkpoint on shutdown failed");
    }
}
