//! A responsive actor loop with bounded workers and round-robin room admission.
use super::{subscription, ObservationRuntimeError};
use crate::ingress_uow::IngressUowError;
use crate::ingress_uow::ObservationWork;
use crate::ingress_uow::RoomObservationRepository;
use crate::ingress_uow::Settle;
use crate::server::routes::websocket::WebSocketState;
use jid::{BareJid, DomainPart};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use waddle_extensions::{ConfiguredRoomObserver, RoomObservationSubscription};
use waddle_xmpp::muc::room_registry_actor::GetOrRestoreDurableRoom;

pub(super) async fn run(
    state: Weak<WebSocketState>,
    muc_domain: DomainPart,
    observer: ConfiguredRoomObserver,
    mut receiver: mpsc::Receiver<BareJid>,
    process_limit: Arc<Semaphore>,
    cancellation: CancellationToken,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut scheduler = super::scheduler::Scheduler::new(observer.max_concurrent);
    let mut active = HashMap::new();
    let mut workers = JoinSet::new();
    let mut recovery_cursor = None;
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => break,
            room = receiver.recv() => match room {
                Some(room) => scheduler.wake(room),
                None => break,
            },
            Some(completed) = workers.join_next_with_id(), if !workers.is_empty() => {
                let (id, more_work) = match completed {
                    Ok((id, Ok(more_work))) => (id, more_work),
                    Ok((id, Err(error))) => {
                        tracing::warn!(category = "worker_deferred", %error, "room observation worker deferred");
                        (id, false)
                    }
                    Err(error) => {
                        tracing::warn!(category = "task_interrupted", cancelled = error.is_cancelled(), "room observation task ended unexpectedly; started callbacks retry after lease expiry");
                        (error.id(), false)
                    }
                };
                if let Some(room) = active.remove(&id) {
                    scheduler.completed(room, more_work);
                }
            },
            _ = tick.tick() => {
                let Some(state) = state.upgrade() else { break; };
                match due_rooms(&state, &muc_domain, &observer, recovery_cursor.as_ref()).await {
                    Ok(rooms) => {
                        recovery_cursor = rooms.last().cloned();
                        for room in rooms { scheduler.wake(room); }
                    },
                    Err(error) => tracing::warn!(category = "recovery_deferred", %error, "room observation recovery deferred"),
                }
            }
        }
        while workers.len() < observer.max_concurrent as usize {
            let Ok(permit) = process_limit.clone().try_acquire_owned() else {
                break;
            };
            let Some(room) = scheduler.next() else {
                break;
            };
            let Some(state) = state.upgrade() else {
                break;
            };
            let subscription = subscription(&observer, room.clone());
            let handle = workers.spawn(async move {
                let _permit = permit;
                process_room(&state, &subscription).await
            });
            active.insert(handle.id(), room);
        }
    }
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

async fn due_rooms(
    state: &WebSocketState,
    muc_domain: &DomainPart,
    observer: &ConfiguredRoomObserver,
    after: Option<&BareJid>,
) -> Result<Vec<BareJid>, ObservationRuntimeError> {
    // The MUC service's tenant holds its rooms' observations (ADR-0022).
    let authority = state.ingress_of(&BareJid::from_parts(None, muc_domain));
    // A read: it does not wait for the writer.
    let mut tx = authority.observation_read().await?;
    let rooms = RoomObservationRepository::due_rooms(
        &mut tx,
        muc_domain,
        observer,
        after,
        crate::time::now_ms(),
        512,
    )
    .await?;
    tx.commit().await?;
    Ok(rooms)
}

async fn process_room(
    state: &Arc<WebSocketState>,
    subscription: &RoomObservationSubscription,
) -> Result<bool, ObservationRuntimeError> {
    // Observers see only rooms of their own tenant, including work that
    // predates this check: the manager is the one of the room's tenant.
    let Some((_, manager)) = super::room_observer_manager(state, &subscription.room) else {
        return Ok(false);
    };
    // Only the current hosted-room owner invokes an installation observer.
    if !matches!(
        state
            .deps
            .protocol
            .room_registry
            .ask(GetOrRestoreDurableRoom {
                room_jid: subscription.room.clone(),
            })
            .reply_timeout(Duration::from_secs(5))
            .await,
        Ok(Some(_))
    ) {
        return Ok(false);
    }
    super::publication::publish_pending(state, subscription).await?;
    let authority = state.ingress_of(&subscription.room);
    let work = crate::ingress_uow::run_with_retry(5, || {
        let subscription = subscription.clone();
        authority.observation_write(move |write| {
            RoomObservationRepository::claim_in_write(
                write.transaction_mut(),
                &subscription,
                crate::time::now_ms(),
            )
            .map(Settle::Commit)
            .map_err(IngressUowError::from)
        })
    })
    .await
    .map_err(|error| ObservationRuntimeError::Ingress(error.last_error))?;
    let Some(work) = work else {
        return Ok(false);
    };
    let started = std::time::Instant::now();
    let outcome = crate::ingress_uow::run_with_retry(5, || {
        invoke_if_started(
            authority.observation_write({
                let work = work.clone();
                move |write| {
                    RoomObservationRepository::start_in_write(
                        write.transaction_mut(),
                        &work,
                        crate::time::now_ms(),
                    )
                    .map(Settle::Commit)
                    .map_err(IngressUowError::from)
                }
            }),
            async || {
                super::telemetry::started(&work.source.observed_at, work.attempt);
                manager
                    .observe_room_message_with_delivery(
                        subscription,
                        work.source.clone(),
                        work.body.clone(),
                        super::capability::ObservationDeliveryCapability::new(state, &work),
                    )
                    .await
            },
        )
    })
    .await
    .map_err(|error| ObservationRuntimeError::Ingress(error.last_error))?;
    let Some(outcome) = outcome else {
        return Ok(false);
    };
    let duration = started.elapsed();
    // Retrying persistence reuses the approved response and cannot re-enter
    // the guest/provider when canonical lock acquisition contends.
    let saved = persist_outcome(state, &work, &outcome).await?;
    super::telemetry::finished(work.attempt, &outcome, duration, saved);
    if saved {
        super::publication::publish_pending(state, subscription).await?;
    }
    Ok(saved)
}

pub(super) async fn persist_outcome(
    state: &WebSocketState,
    work: &ObservationWork,
    outcome: &waddle_extensions::RoomObservationOutcome,
) -> Result<bool, ObservationRuntimeError> {
    let authority = state.ingress_of(&work.subscription.room);
    crate::ingress_uow::run_with_retry(5, || {
        let work = work.clone();
        let outcome = outcome.clone();
        authority.observation_write(move |write| {
            RoomObservationRepository::finish_in_write(
                write.transaction_mut(),
                &work,
                &outcome,
                crate::time::now_ms(),
            )
            .map(Settle::Commit)
            .map_err(IngressUowError::from)
        })
    })
    .await
    .map_err(|error| ObservationRuntimeError::Ingress(error.last_error))
}

/// The callback must not even be constructed until the started marker commits.
/// Cancellation on either side of this await leaves safe durable evidence:
/// a reclaimable reservation before commit, a bounded unresolved start afterwards.
async fn invoke_if_started(
    started: impl Future<Output = Result<bool, IngressUowError>>,
    invoke: impl AsyncFnOnce() -> waddle_extensions::RoomObservationOutcome,
) -> Result<Option<waddle_extensions::RoomObservationOutcome>, IngressUowError> {
    if !started.await? {
        return Ok(None);
    }
    Ok(Some(invoke().await))
}

#[cfg(test)]
#[path = "tests/invocation.rs"]
mod tests;
