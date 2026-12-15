//! Single-supervisor retry handoff for producer-side database outages.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::warn;
use waddle_sfu::{
    HangupPersistence, HangupRequest, RevokedTokenBatch, RevokedTokenReceipt, RevokedTokenSink,
    TeardownOutbox, TeardownPersistenceOutcome,
};

use crate::call_binding_runtime::CallBindingManagerError;
use crate::server::AppState;

use super::{CallTeardownIntent, CallTeardownOutboxStore};

#[derive(Default)]
struct RetryState {
    running: bool,
    pending: HashMap<PersistenceBatch, watch::Sender<bool>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum PersistenceBatch {
    Teardown(Vec<CallTeardownIntent>),
    Revocation(RevokedTokenBatch),
}

/// Coalesces related teardown batches behind one retry task. Producers use
/// this only after their direct atomic insert fails, so the normal path has no
/// queueing or task handoff.
#[derive(Clone)]
pub(crate) struct CallTeardownPersistenceSupervisor {
    store: Arc<CallTeardownOutboxStore>,
    runtime: Handle,
    tracker: TaskTracker,
    state: Arc<Mutex<RetryState>>,
    revocations: Arc<Mutex<RetryState>>,
    stop: CancellationToken,
}

impl CallTeardownPersistenceSupervisor {
    pub(crate) fn new(store: Arc<CallTeardownOutboxStore>, runtime: Handle) -> Self {
        Self::new_cancellable(store, runtime, CancellationToken::new())
    }

    pub(crate) fn new_cancellable(
        store: Arc<CallTeardownOutboxStore>,
        runtime: Handle,
        stop: CancellationToken,
    ) -> Self {
        Self {
            store,
            runtime,
            tracker: TaskTracker::new(),
            state: Arc::default(),
            revocations: Arc::default(),
            stop,
        }
    }

    pub(crate) fn tracker(&self) -> &TaskTracker {
        &self.tracker
    }

    pub(crate) async fn drain(&self) {
        self.tracker.close();
        self.tracker.wait().await;
    }

    pub(crate) fn retry_batch(&self, intents: Vec<CallTeardownIntent>) {
        let _ = self.track_batch(PersistenceBatch::Teardown(intents));
    }

    /// A durable media-retirement receipt must outlive even a successful
    /// in-memory handoff. All waiters on an identical batch share its commit
    /// notification. A cancelled supervisor closes it without confirmation.
    pub(crate) async fn persist_batch(&self, intents: Vec<CallTeardownIntent>) -> bool {
        let Some(mut completion) = self.track_batch(PersistenceBatch::Teardown(intents)) else {
            return false;
        };
        let persisted = completion.wait_for(|persisted| *persisted).await;
        persisted.is_ok()
    }

    fn track_batch(&self, batch: PersistenceBatch) -> Option<watch::Receiver<bool>> {
        if self.stop.is_cancelled() {
            return None;
        }
        // A teardown retry may back off indefinitely. Revocation writes
        // use their own worker so departure webhooks can make progress.
        let queue = match &batch {
            PersistenceBatch::Teardown(_) => &self.state,
            PersistenceBatch::Revocation(_) => &self.revocations,
        };
        let completion = {
            let mut state = queue
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            if self.stop.is_cancelled() {
                return None;
            }
            let completion = state
                .pending
                .entry(batch)
                .or_insert_with(|| watch::channel(false).0)
                .subscribe();
            if state.running {
                return Some(completion);
            }
            state.running = true;
            completion
        };

        let store = Arc::clone(&self.store);
        let state = Arc::clone(queue);
        let stop = self.stop.clone();
        let token = self.tracker.token();
        self.runtime.spawn(async move {
            let _token = token;
            loop {
                let batch = {
                    let mut state = state
                        .lock()
                        .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                    if stop.is_cancelled() {
                        state.pending.clear();
                        state.running = false;
                        break;
                    }
                    // Keep the in-flight batch in the set until successful
                    // persistence, so identical redeliveries during backoff
                    // don't create separate retry work or duplicate rows.
                    let Some(batch) = state.pending.keys().next().cloned() else {
                        state.running = false;
                        break;
                    };
                    batch
                };
                let persisted = persist_with_retry(&store, &batch, &stop, None).await;
                let mut state = state
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                if !persisted {
                    state.pending.clear();
                    state.running = false;
                    break;
                }
                if let Some(completion) = state.pending.remove(&batch) {
                    completion.send_replace(true);
                }
            }
        });
        Some(completion)
    }

    #[cfg(test)]
    pub(super) fn state_snapshot(&self) -> (bool, usize) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        (state.running, state.pending.len())
    }
}

impl RevokedTokenSink for CallTeardownPersistenceSupervisor {
    fn submit(&self, batch: RevokedTokenBatch) -> RevokedTokenReceipt {
        self.track_batch(PersistenceBatch::Revocation(batch))
            .map_or_else(
                RevokedTokenReceipt::unavailable,
                RevokedTokenReceipt::pending,
            )
    }
}

async fn persist_with_retry(
    store: &CallTeardownOutboxStore,
    batch: &PersistenceBatch,
    stop: &CancellationToken,
    request: Option<HangupRequest>,
) -> bool {
    let mut retry_delay = Duration::from_secs(5);
    loop {
        let attempt = async {
            match batch {
                PersistenceBatch::Teardown(intents) => store
                    .enqueue_guarded_batch(intents, request.clone())
                    .await
                    .map(|_| ()),
                PersistenceBatch::Revocation(batch) => {
                    crate::call_revoked_tokens::persist(&store.db, batch)
                        .await
                        .map_err(Into::into)
                }
            }
        };
        let attempt = tokio::select! {
            biased;
            () = stop.cancelled() => return false,
            attempt = attempt => attempt,
        };
        match attempt {
            Ok(_) => return true,
            Err(error) => {
                tracing::warn!(
                    %error,
                    retry_delay_ms = retry_delay.as_millis(),
                    "call teardown producer persistence retry failed"
                );
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return false,
                    () = tokio::time::sleep(retry_delay) => {}
                }
                retry_delay = retry_delay
                    .saturating_mul(2)
                    .min(Duration::from_secs(10 * 60));
            }
        }
    }
}

/// The production SFU failure sink waits for an authoritative durable insert,
/// not merely an in-memory retry handoff. In durable mode it resolves the
/// call's owning tenant; the deployment store is only the legacy fallback.
pub(crate) fn teardown_outbox(
    state: &Arc<AppState>,
    sink_persistence: CallTeardownPersistenceSupervisor,
    durable_calls: bool,
) -> TeardownOutbox {
    let weak_state = Arc::downgrade(state);
    let tracker = sink_persistence.tracker().clone();
    let batch_state = weak_state.clone();
    let batch_persistence = sink_persistence.clone();
    let persist = Arc::new(
        move |batch: Vec<waddle_sfu::CallTeardownIntentLite>,
              request: HangupRequest|
              -> BoxFuture<'static, HangupPersistence> {
            let intents = batch.into_iter().map(CallTeardownIntent::from).collect();
            Box::pin(persist_effects(
                batch_state.clone(),
                batch_persistence.clone(),
                durable_calls,
                intents,
                Some(request),
            ))
        },
    );
    TeardownOutbox {
        report: Arc::new(move |intent| {
            let commit = persist_effects(
                weak_state.clone(),
                sink_persistence.clone(),
                durable_calls,
                vec![intent.into()],
                None,
            );
            Box::pin(async move {
                match commit.await {
                    HangupPersistence::Queued => TeardownPersistenceOutcome::Persisted,
                    _ => TeardownPersistenceOutcome::Abandoned,
                }
            })
        }),
        track: Arc::new(move || Box::new(tracker.token())),
        persist,
    }
}

async fn persist_effects(
    weak_state: Weak<AppState>,
    sink_persistence: CallTeardownPersistenceSupervisor,
    durable_calls: bool,
    intents: Vec<CallTeardownIntent>,
    request: Option<HangupRequest>,
) -> HangupPersistence {
    let Some(intent) = intents.first() else {
        return HangupPersistence::Abandoned;
    };
    if intents
        .iter()
        .any(|other| other.call_id != intent.call_id || other.binding_id != intent.binding_id)
    {
        return HangupPersistence::Abandoned;
    }
    if !durable_calls {
        if request.as_ref().is_some_and(|request| request.inline) && intent.binding_id.is_none() {
            if let Ok(ids) = sink_persistence.store.enqueue_batch(&intents).await {
                return sink_persistence
                    .store
                    .claim_inline(&ids)
                    .await
                    .unwrap_or_else(|error| {
                        warn!(%error, "inline claim failed; durable drain retains custody");
                        HangupPersistence::Queued
                    });
            }
        }
        return if sink_persistence.persist_batch(intents).await {
            HangupPersistence::Queued
        } else {
            HangupPersistence::Abandoned
        };
    }
    if intent.binding_id.is_none() {
        warn!("refusing an unbound provider teardown in durable call mode");
        return HangupPersistence::Abandoned;
    }
    let mut retry_delay = Duration::from_secs(5);
    loop {
        // Do not keep the app alive while a tenant's storage is
        // unavailable. Resolve the current owner again when a
        // supervisor is detached or its persistence is cancelled.
        let supervisor = {
            let Some(state) = weak_state.upgrade() else {
                return HangupPersistence::Abandoned;
            };
            state
                .call_binding_manager()
                .map(|manager| manager.binding_persistence(&intent.call_id))
        };
        match supervisor {
            Some(Ok(supervisor)) => {
                // The reporter polls independent sink futures. A
                // batch handoff alone does not acknowledge its receipt;
                // wait for the supervisor's actual SQL commit.
                let persisted = if let Some(request) = &request {
                    // The SFU reporter coalesces these by signaling revision.
                    // Do not join the ordinary retry queue: its key contains
                    // only wire evidence which a refresh can reuse verbatim.
                    persist_with_retry(
                        &supervisor.store,
                        &PersistenceBatch::Teardown(intents.clone()),
                        &supervisor.stop,
                        Some(request.clone()),
                    )
                    .await
                } else {
                    supervisor.persist_batch(intents.clone()).await
                };
                if persisted {
                    return HangupPersistence::Queued;
                }
            }
            Some(Err(CallBindingManagerError::UnknownOwner | CallBindingManagerError::Stopped)) => {
                warn!("abandoning a reported teardown whose owning tenant is no longer served");
                return HangupPersistence::Abandoned;
            }
            Some(Err(error)) => {
                warn!(%error, "call teardown owning storage temporarily unavailable; retaining receipt");
            }
            None => {
                warn!("call teardown binding manager unavailable; retaining receipt");
            }
        }
        tokio::time::sleep(retry_delay).await;
        retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(60));
    }
}

/// Select the call owner's durable store before persisting any teardown work.
/// The deployment store is only for legacy/test configurations without a
/// durable call binding manager.
pub(crate) async fn enqueue_for_call(
    state: &crate::server::routes::websocket::WebSocketState,
    intent: CallTeardownIntent,
) -> Result<(), super::CallTeardownOutboxError> {
    if let Some(manager) = state.deps.app_state.call_binding_manager() {
        let (store, supervisor) = manager
            .binding_teardown_producer(&intent.call_id)
            .map_err(|_| super::CallTeardownOutboxError::OwningTenantUnavailable)?;
        if let Err(error) = store.enqueue(intent.clone()).await {
            supervisor.retry_batch(vec![intent]);
            return Err(error);
        }
    } else if let Err(error) = state
        .deps
        .protocol
        .call_teardown_outbox
        .enqueue(intent.clone())
        .await
    {
        state
            .deps
            .protocol
            .call_teardown_persistence
            .retry_batch(vec![intent]);
        return Err(error);
    }
    Ok(())
}

/// Atomic related teardown work must remain together in its owning store.
pub(crate) async fn enqueue_batch_for_call(
    state: &crate::server::routes::websocket::WebSocketState,
    intents: Vec<CallTeardownIntent>,
) -> Result<(), super::CallTeardownOutboxError> {
    let Some(first) = intents.first() else {
        return Ok(());
    };
    if intents.iter().any(|intent| intent.call_id != first.call_id) {
        return Err(super::CallTeardownOutboxError::OwningTenantUnavailable);
    }
    if let Some(manager) = state.deps.app_state.call_binding_manager() {
        let (store, supervisor) = manager
            .binding_teardown_producer(&first.call_id)
            .map_err(|_| super::CallTeardownOutboxError::OwningTenantUnavailable)?;
        if let Err(error) = store.enqueue_batch(&intents).await {
            supervisor.retry_batch(intents);
            return Err(error);
        }
    } else if let Err(error) = state
        .deps
        .protocol
        .call_teardown_outbox
        .enqueue_batch(&intents)
        .await
    {
        state
            .deps
            .protocol
            .call_teardown_persistence
            .retry_batch(intents);
        return Err(error);
    }
    Ok(())
}
