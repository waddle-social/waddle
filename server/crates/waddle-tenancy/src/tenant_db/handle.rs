//! The cloneable async handle to a tenant's owner thread.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::oneshot;

use crate::tenant_db::error::TenantDbError;
use crate::tenant_db::options::TenantDbOptions;
use crate::tenant_db::value::{Row, Value};
use crate::tenant_db::worker::{serve, Job, Msg, Tx, Worker};

struct Inner {
    tx: UnboundedSender<Msg>,
    path: PathBuf,
    join: Mutex<Option<JoinHandle<()>>>,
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
        let name = format!(
            "tenant-db:{}",
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")
        );
        let join = thread::Builder::new()
            .name(name)
            .spawn(move || match Worker::open(&thread_path, &opts) {
                Ok(worker) => {
                    let _ = ready_tx.send(Ok(()));
                    serve(worker, rx, slot);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| TenantDbError::io("spawning tenant db owner thread", e))?;
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                inner: Arc::new(Inner {
                    tx,
                    path,
                    join: Mutex::new(Some(join)),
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
        let (reply, rx) = oneshot::channel();
        let job: Job = Box::new(move |worker| {
            if reply.is_closed() {
                return;
            }
            let _ = reply.send(f(worker));
        });
        self.inner
            .tx
            .send(Msg::Job(job))
            .map_err(|_| TenantDbError::Closed)?;
        rx.await.map_err(|_| TenantDbError::Closed)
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
        self.call(move |w| w.query(&sql, &params)).await?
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
