//! Single-supervisor retry handoff for producer-side database outages.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{CallTeardownIntent, CallTeardownOutboxStore};

#[derive(Default)]
struct RetryState {
    running: bool,
    pending: HashSet<Vec<CallTeardownIntent>>,
}

/// Coalesces related teardown batches behind one retry task. Producers use
/// this only after their direct atomic insert fails, so the normal path has no
/// queueing or task handoff.
#[derive(Clone)]
pub(crate) struct CallTeardownPersistenceSupervisor {
    store: Arc<CallTeardownOutboxStore>,
    runtime: Handle,
    state: Arc<Mutex<RetryState>>,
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
            state: Arc::new(Mutex::new(RetryState::default())),
            stop,
        }
    }

    pub(crate) fn retry_batch(&self, intents: Vec<CallTeardownIntent>) {
        if self.stop.is_cancelled() {
            return;
        }
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            state.pending.insert(intents);
            if state.running {
                return;
            }
            state.running = true;
        }

        let store = Arc::clone(&self.store);
        let state = Arc::clone(&self.state);
        let stop = self.stop.clone();
        self.runtime.spawn(async move {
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
                    let Some(batch) = state.pending.iter().next().cloned() else {
                        state.running = false;
                        break;
                    };
                    batch
                };
                let persisted = persist_with_retry(&store, &batch, &stop).await;
                let mut state = state
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                if !persisted {
                    state.pending.clear();
                    state.running = false;
                    break;
                }
                state.pending.remove(&batch);
            }
        });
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

async fn persist_with_retry(
    store: &CallTeardownOutboxStore,
    intents: &[CallTeardownIntent],
    stop: &CancellationToken,
) -> bool {
    let mut retry_delay = Duration::from_secs(5);
    loop {
        let attempt = tokio::select! {
            biased;
            () = stop.cancelled() => return false,
            attempt = store.enqueue_batch(intents) => attempt,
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

/// Select the call owner's durable store before persisting any teardown work.
/// The deployment store is only for legacy/test configurations without a
/// durable call binding manager.
pub(crate) async fn enqueue_for_call(
    state: &crate::server::routes::websocket::WebSocketState,
    intent: CallTeardownIntent,
) -> Result<(), super::CallTeardownOutboxError> {
    if let Some(manager) = state.deps.app_state.call_binding_manager() {
        let store = manager
            .binding_outbox(&intent.call_id)
            .ok_or(super::CallTeardownOutboxError::OwningTenantUnavailable)?;
        if let Err(error) = store.enqueue(intent.clone()).await {
            if let Some(supervisor) = manager.binding_persistence(&intent.call_id) {
                supervisor.retry_batch(vec![intent]);
            }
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
        let store = manager
            .binding_outbox(&first.call_id)
            .ok_or(super::CallTeardownOutboxError::OwningTenantUnavailable)?;
        if let Err(error) = store.enqueue_batch(&intents).await {
            if let Some(supervisor) = manager.binding_persistence(&first.call_id) {
                supervisor.retry_batch(intents);
            }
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
