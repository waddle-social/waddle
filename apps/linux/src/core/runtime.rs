//! Dedicated Tokio runtime bridge and graceful shutdown registry.
//!
//! `WaddleClient` (`waddle-xmpp-client-ffi`), `reqwest`, and `livekit` require
//! a Tokio reactor. GPUI runs on its own foreground/background executors, so
//! every Tokio future is spawned onto this runtime and bridged back via
//! channels or oneshots.

use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use waddle_xmpp_client_ffi::WaddleClient;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("waddle-tokio")
            .enable_all()
            .build()
            .unwrap_or_else(|error| panic!("the tokio runtime failed to start: {error}"))
    })
}

/// Callback invoked during shutdown to drop active LiveKit media sessions
/// before disconnecting XMPP streams.
type MediaShutdownHook = Box<dyn FnOnce() + Send>;

static ACTIVE_CLIENTS: OnceLock<Mutex<Vec<Arc<WaddleClient>>>> = OnceLock::new();
static MEDIA_HOOKS: OnceLock<Mutex<Vec<MediaShutdownHook>>> = OnceLock::new();

fn active_clients() -> &'static Mutex<Vec<Arc<WaddleClient>>> {
    ACTIVE_CLIENTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn media_hooks() -> &'static Mutex<Vec<MediaShutdownHook>> {
    MEDIA_HOOKS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Spawn a future onto the dedicated Tokio runtime.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future)
}

/// Spawn a blocking closure onto the Tokio blocking pool.
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    runtime().spawn_blocking(f)
}

/// Register an active `WaddleClient` so graceful shutdown can disconnect it.
pub fn register_client(client: &Arc<WaddleClient>) {
    if let Ok(mut guard) = active_clients().lock() {
        if !guard.iter().any(|existing| Arc::ptr_eq(existing, client)) {
            guard.push(Arc::clone(client));
        }
    }
}

/// Unregister a `WaddleClient` after explicit disconnect or teardown.
pub fn unregister_client(client: &Arc<WaddleClient>) {
    if let Ok(mut guard) = active_clients().lock() {
        guard.retain(|existing| !Arc::ptr_eq(existing, client));
    }
}

/// Register a cleanup hook for an active LiveKit room / audio device session.
pub fn register_media_shutdown(hook: MediaShutdownHook) {
    if let Ok(mut guard) = media_hooks().lock() {
        guard.push(hook);
    }
}

/// Disconnect all registered clients and drop media sessions before exit,
/// bounded by [`SHUTDOWN_TIMEOUT`] so shutdown cannot hang indefinitely.
pub fn shutdown() {
    let hooks = match media_hooks().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => Vec::new(),
    };
    for hook in hooks {
        hook();
    }

    let clients = match active_clients().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => Vec::new(),
    };
    if clients.is_empty() {
        return;
    }

    runtime().block_on(async move {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, async move {
            let mut joins = Vec::with_capacity(clients.len());
            for client in clients {
                joins.push(tokio::spawn(async move {
                    client.disconnect().await;
                }));
            }
            for join in joins {
                let _ = join.await;
            }
        })
        .await;
    });
}
