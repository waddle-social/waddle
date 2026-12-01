//! The cloneable async handle to a tenant's owner thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel as std_channel;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::oneshot;

use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::options::TenantDbOptions;
use crate::tenant_db::tx::{
    BeginReq, Faults, Stats, TenantTxHandle, TxMode, TxShared, TxStats, WriteRegistry,
};
use crate::tenant_db::value::{Row, Value};
use crate::tenant_db::worker::{serve, Job, Msg, Tx, Worker, WorkerShared};

struct Reader {
    tx: UnboundedSender<Msg>,
    join: Mutex<Option<JoinHandle<()>>>,
}

struct Inner {
    tx: UnboundedSender<Msg>,
    path: PathBuf,
    join: Mutex<Option<JoinHandle<()>>>,
    readers: Vec<Reader>,
    next_reader: AtomicUsize,
    stats: Arc<Stats>,
    faults: Arc<Faults>,
    writers: Arc<WriteRegistry>,
}

/// Only plain `SELECT`/`VALUES` statements go to read connections (which are
/// `query_only`); `... RETURNING`, CTEs and anything unrecognised take the
/// writer thread.
fn is_plain_select(sql: &str) -> bool {
    let head: String = sql
        .trim_start()
        .chars()
        .take(6)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    head == "SELECT" || head == "VALUES"
}

/// Open `n` read-only owner threads on the writer's database.
fn spawn_readers(
    writer: &Worker,
    path: &Path,
    opts: &TenantDbOptions,
    shared: &WorkerShared,
    n: usize,
) -> Result<Vec<Reader>, TenantDbError> {
    let mut readers = Vec::with_capacity(n);
    for i in 0..n {
        let db = writer.database();
        let (tx, rx) = unbounded_channel();
        let (ready_tx, ready_rx) = std_channel();
        let (thread_path, thread_opts) = (path.to_path_buf(), opts.clone());
        let thread_shared = WorkerShared {
            stats: Arc::clone(&shared.stats),
            faults: Arc::clone(&shared.faults),
        };
        let name = format!(
            "tenant-db-r{i}:{}",
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")
        );
        let join = thread::Builder::new()
            .name(name)
            .spawn(move || {
                match Worker::open_reader(db, &thread_path, &thread_opts, &thread_shared) {
                    Ok(worker) => {
                        let _ = ready_tx.send(Ok(()));
                        serve(worker, rx, None);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| TenantDbError::io("spawning tenant db reader thread", e))?;
        match ready_rx.recv() {
            Ok(Ok(())) => readers.push(Reader {
                tx,
                join: Mutex::new(Some(join)),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                return Err(e);
            }
            Err(_) => return Err(TenantDbError::Closed),
        }
    }
    Ok(readers)
}

/// Handle to one tenant database. Clones share the owner thread. When the last
/// clone is dropped the channel closes; the thread checkpoints and exits.
#[derive(Clone)]
pub struct TenantDb {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TenantDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantDb")
            .field("path", &self.inner.path)
            .finish()
    }
}

impl TenantDb {
    /// Open (creating if absent) the database file and start its owner thread.
    ///
    /// Opening the same file twice in one process creates two owners and is
    /// the caller's responsibility to avoid (the pool above this layer keys
    /// open databases by tenant).
    pub async fn open(
        path: impl AsRef<Path>,
        opts: TenantDbOptions,
    ) -> Result<Self, TenantDbError> {
        let path = path.as_ref().to_path_buf();
        let slot = opts.limit.acquire()?;
        let (tx, rx) = unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let thread_path = path.clone();
        let stats = Arc::new(Stats::default());
        let faults = Arc::new(Faults::default());
        let shared = WorkerShared {
            stats: Arc::clone(&stats),
            faults: Arc::clone(&faults),
        };
        let name = format!(
            "tenant-db:{}",
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")
        );
        let join = thread::Builder::new()
            .name(name)
            .spawn(move || {
                let worker = match Worker::open(&thread_path, &opts, &shared) {
                    Ok(worker) => worker,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                match spawn_readers(&worker, &thread_path, &opts, &shared, opts.read_connections) {
                    Ok(readers) => {
                        let _ = ready_tx.send(Ok(readers));
                        serve(worker, rx, Some(slot));
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| TenantDbError::io("spawning tenant db owner thread", e))?;
        match ready_rx.await {
            Ok(Ok(readers)) => Ok(Self {
                inner: Arc::new(Inner {
                    tx,
                    path,
                    join: Mutex::new(Some(join)),
                    readers,
                    next_reader: AtomicUsize::new(0),
                    stats,
                    faults,
                    writers: Arc::new(WriteRegistry::default()),
                }),
            }),
            Ok(Err(e)) => {
                let _ = tokio::task::spawn_blocking(move || join.join()).await;
                Err(e)
            }
            Err(_) => Err(TenantDbError::Closed),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Send a job to the owner thread. If the caller drops this future before
    /// the thread starts the job, the job is skipped.
    async fn call<T, F>(&self, f: F) -> Result<T, TenantDbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Worker) -> T + Send + 'static,
    {
        self.inner.writers.check()?;
        self.call_on(&self.inner.tx, f).await
    }

    /// The thread that serves reads: a read connection if any, else the owner.
    fn read_target(&self) -> &UnboundedSender<Msg> {
        let readers = &self.inner.readers;
        if readers.is_empty() {
            return &self.inner.tx;
        }
        let i = self.inner.next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
        readers.get(i).map_or(&self.inner.tx, |r| &r.tx)
    }

    async fn call_on<T, F>(&self, target: &UnboundedSender<Msg>, f: F) -> Result<T, TenantDbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Worker) -> T + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        let job: Job = Box::new(move |worker| {
            if reply.is_closed() {
                return;
            }
            let _ = reply.send(f(worker));
        });
        target
            .send(Msg::Job(job))
            .map_err(|_| TenantDbError::Closed)?;
        rx.await.map_err(|_| TenantDbError::Closed)
    }

    /// Begin an interactive transaction.
    ///
    /// `Write` is `BEGIN IMMEDIATE` on the owner thread; `Read` is
    /// `BEGIN DEFERRED` on a read connection (or the owner when the tenant has
    /// none). The serving thread handles only this transaction until it ends.
    ///
    /// Returns [`TenantDbError::ReentrantTransaction`] at once if the calling
    /// task already holds a write transaction on this tenant (and, for reads
    /// served by the owner, for `Read` too). Spawned tasks do not inherit that
    /// identity.
    pub async fn begin(&self, mode: TxMode) -> Result<TenantTxHandle, TenantDbError> {
        let (guard, target) = match mode {
            TxMode::Write => (self.inner.writers.enter()?, &self.inner.tx),
            TxMode::Read => {
                if self.inner.readers.is_empty() {
                    self.inner.writers.check()?;
                }
                (None, self.read_target())
            }
        };
        let (cmd_tx, cmds) = std_channel();
        let shared = Arc::new(TxShared::default());
        let (reply, rx) = oneshot::channel();
        target
            .send(Msg::Begin(BeginReq {
                mode,
                shared: Arc::clone(&shared),
                cmds,
                reply,
            }))
            .map_err(|_| TenantDbError::Closed)?;
        rx.await.map_err(|_| TenantDbError::Closed)??;
        Ok(TenantTxHandle::new(cmd_tx, shared, mode, guard))
    }

    /// Counters for slow statement gaps and idle-timeout rollbacks.
    #[must_use]
    pub fn tx_stats(&self) -> TxStats {
        self.inner.stats.snapshot()
    }

    /// Test-only fault injection: the next `COMMIT` is applied but its reply is
    /// dropped, as if the owner thread died after committing.
    #[doc(hidden)]
    pub fn inject_drop_next_commit_reply(&self) {
        self.inner
            .faults
            .drop_next_commit_reply
            .store(true, Ordering::Release);
    }

    /// Execute a statement that returns no rows; returns rows changed. For
    /// `SELECT` and `... RETURNING` use [`TenantDb::query`] (turso's execute
    /// rejects row-returning statements).
    pub async fn execute(
        &self,
        sql: impl Into<String>,
        params: impl Into<Vec<Value>>,
    ) -> Result<u64, TenantDbError> {
        let sql = sql.into();
        let params = params.into();
        self.call(move |w| w.execute(&sql, &params)).await?
    }

    /// Run a row-returning statement and collect all rows.
    pub async fn query(
        &self,
        sql: impl Into<String>,
        params: impl Into<Vec<Value>>,
    ) -> Result<Vec<Row>, TenantDbError> {
        let sql = sql.into();
        let params = params.into();
        if self.inner.readers.is_empty() || !is_plain_select(&sql) {
            self.call(move |w| w.query(&sql, &params)).await?
        } else {
            self.call_on(self.read_target(), move |w| w.query(&sql, &params))
                .await?
        }
    }

    /// Run `f` as one transaction (`BEGIN IMMEDIATE` .. `COMMIT`) entirely on
    /// the owner thread. It rolls back if `f` returns `Err` or panics.
    ///
    /// Cancellation: dropping this future before the thread starts it skips
    /// the transaction. Once started it runs to completion (commit or
    /// rollback) regardless; the caller just no longer sees the result.
    /// `BEGIN`/`COMMIT` are retried on busy/conflict; `f` is never re-run.
    pub async fn transaction<T, E, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<TenantDbError> + Send + 'static,
        F: FnOnce(&mut Tx<'_>) -> Result<T, E> + Send + 'static,
    {
        match self.call(move |w| w.run_tx(f)).await {
            Ok(result) => result,
            Err(e) => Err(E::from(e)),
        }
    }

    /// Verify the `schema_version` row equals `expected`.
    pub async fn ensure_schema_version(&self, expected: i64) -> Result<(), TenantDbError> {
        self.call(move |w| w.check_schema_version(expected)).await?
    }

    /// `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub async fn checkpoint(&self) -> Result<(), TenantDbError> {
        self.call(Worker::checkpoint).await?
    }

    /// Stop the owner thread after queued work, checkpoint, and join it. Other
    /// clones of this handle fail with [`TenantDbError::Closed`] afterwards.
    pub async fn close(self) -> Result<(), TenantDbError> {
        for reader in &self.inner.readers {
            let (reply, rx) = oneshot::channel();
            if reader.tx.send(Msg::Shutdown(reply)).is_ok() {
                let _ = rx.await;
            }
            let join = reader
                .join
                .lock()
                .map_err(|_| TenantDbError::Closed)?
                .take();
            if let Some(join) = join {
                let _ = tokio::task::spawn_blocking(move || join.join()).await;
            }
        }
        let (reply, rx) = oneshot::channel();
        let sent = self.inner.tx.send(Msg::Shutdown(reply)).is_ok();
        let result = if sent {
            rx.await.map_err(|_| TenantDbError::Closed)?
        } else {
            Ok(())
        };
        let join = self
            .inner
            .join
            .lock()
            .map_err(|_| TenantDbError::Closed)?
            .take();
        if let Some(join) = join {
            tokio::task::spawn_blocking(move || join.join())
                .await
                .map_err(|_| TenantDbError::Closed)?
                .map_err(|_| TenantDbError::Closed)?;
        }
        result
    }
}
