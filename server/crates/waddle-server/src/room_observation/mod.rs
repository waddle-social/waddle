//! Supervised installation actors. Room mailboxes carry bounded wake hints;
//! committed database work, not notification delivery, determines progress.
use crate::ingress_uow::IngressUowError;
use crate::ingress_uow::ObservationError;
mod actor;
mod capability;
mod publication;
mod scheduler;
mod telemetry;

use crate::ingress_uow::{initialize_room_observations, RoomObservationRepository};
use crate::server::routes::websocket::WebSocketState;
use jid::BareJid;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::task::TaskTracker;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::{ConfiguredRoomObserver, PluginId, RoomObservationSubscription};
use waddle_xmpp::muc::room_actor::{
    NotifyRoomExtensions, RoomExtensionSubscriber, SubscribeRoomExtension,
};
use waddle_xmpp::muc::room_registry_actor::GetRoom;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ObservationRuntimeError {
    #[error(transparent)]
    Ingress(#[from] IngressUowError),
    #[error(transparent)]
    Store(#[from] ObservationError),
    #[error("room result has invalid host identity")]
    InvalidResult,
    #[error("room result owner is unavailable")]
    RoomUnavailable,
    #[error("room result admission was deferred")]
    AdmissionDeferred,
}

pub(crate) struct RoomObservationActors {
    mailboxes: HashMap<(TenantId, PluginId), (ConfiguredRoomObserver, mpsc::Sender<BareJid>)>,
    tasks: TaskTracker,
}

struct SubscriptionMailbox {
    subscription: RoomObservationSubscription,
    sender: mpsc::Sender<BareJid>,
}
impl RoomExtensionSubscriber for SubscriptionMailbox {
    fn subscription(&self) -> &RoomObservationSubscription {
        &self.subscription
    }
    fn try_notify(&self, room: &BareJid) {
        let _ = self.sender.try_send(room.clone());
    }
}

/// The extension manager whose observers see `room`: the manager of the
/// tenant that hosts it, found from the room's MUC service.
///
/// An observer receives message bodies, so it only ever sees rooms of its own
/// tenant, whatever its configured scope names. This fails closed: a room
/// whose MUC service no active tenant runs, or whose tenant runs no
/// extensions, belongs to no observer, and no other tenant's manager is ever
/// a fallback. Every path that hands room content to an observer (dispatch,
/// wake-ups, recovery, invocation) decides through this.
pub(crate) fn room_observer_manager(
    state: &WebSocketState,
    room: &BareJid,
) -> Option<(TenantId, Arc<waddle_extensions::ExtensionManager>)> {
    let tenant = state.deps.app_state.tenant_key_for_room(room)?;
    let manager = state.deps.protocol.extensions.manager(tenant.tenant_id())?;
    (manager.tenant_id() == Some(tenant.tenant_id())).then(|| (tenant.tenant_id().clone(), manager))
}

/// The observers that may see `room`: those of its tenant that select it by
/// scope.
pub(crate) fn room_observation_subscriptions(
    state: &WebSocketState,
    room: &BareJid,
) -> Vec<RoomObservationSubscription> {
    room_observer_manager(state, room)
        .map(|(_, manager)| manager.room_observation_subscriptions(room))
        .unwrap_or_default()
}

impl RoomObservationActors {
    pub(crate) async fn start(state: &Arc<WebSocketState>) -> Result<(), ObservationRuntimeError> {
        // Every tenant runs the observers of its own runtime: its own rows,
        // its own generations, its own actors.
        let tenants: Vec<_> = state
            .deps
            .protocol
            .extensions
            .runtimes()
            .into_iter()
            .map(|runtime| {
                (
                    runtime.tenant_id().clone(),
                    runtime.muc_domain().clone(),
                    runtime.manager().configured_room_observers(),
                )
            })
            .collect();
        // Source freshness is shared across replicas. Even a node with no
        // local observers must invalidate old results on accepted edits or
        // retractions, so it initializes the store and binds an empty service.
        let global = state.deps.app_state.db_pool.global();
        initialize_room_observations(global).await?;
        let authority = &state.deps.protocol.ingress;
        for (_, muc_domain, configured) in &tenants {
            crate::ingress_uow::run_with_retry(5, || async {
                let mut tx = authority.observation_transaction().await?;
                RoomObservationRepository::sync_configured(
                    &mut tx,
                    muc_domain,
                    configured,
                    crate::time::now_ms(),
                )
                .await?;
                tx.commit().await
            })
            .await
            .map_err(|error| ObservationRuntimeError::Ingress(error.last_error))?;
        }
        let tasks = TaskTracker::new();
        let process_limit = Arc::new(Semaphore::new(32));
        let cancellation = authority.observation_cancellation();
        let mut mailboxes = HashMap::new();
        for (tenant_id, muc_domain, configured) in tenants {
            for observer in configured {
                let (sender, receiver) = mpsc::channel(128);
                mailboxes.insert(
                    (tenant_id.clone(), observer.plugin.clone()),
                    (observer.clone(), sender.clone()),
                );
                tasks.spawn(actor::run(
                    Arc::downgrade(state),
                    muc_domain.clone(),
                    observer,
                    receiver,
                    process_limit.clone(),
                    cancellation.clone(),
                ));
            }
        }
        authority.bind_room_observers(Arc::new(Self { mailboxes, tasks }));
        Ok(())
    }

    pub(crate) async fn notify_room(
        &self,
        state: &WebSocketState,
        room: &BareJid,
        plugin: &PluginId,
    ) {
        // The observer that wakes is the one of the tenant hosting the room.
        let Some((tenant_id, _)) = room_observer_manager(state, room) else {
            return;
        };
        let Some((observer, sender)) = self.mailboxes.get(&(tenant_id, plugin.clone())) else {
            return;
        };
        if !observer.scope.includes(room) {
            return;
        }
        let subscription = subscription(observer, room.clone());
        // The same path repairs subscriptions on a newly reclaimed actor.
        if let Ok(Some(actor)) = state
            .deps
            .protocol
            .room_registry
            .ask(GetRoom {
                room_jid: room.clone(),
            })
            .reply_timeout(std::time::Duration::from_millis(100))
            .await
        {
            let subscriber = Arc::new(SubscriptionMailbox {
                subscription,
                sender: sender.clone(),
            });
            if actor
                .ask(SubscribeRoomExtension { subscriber })
                .reply_timeout(std::time::Duration::from_millis(100))
                .await
                .is_ok_and(|accepted| accepted)
            {
                let _ = actor
                    .tell(NotifyRoomExtensions)
                    .mailbox_timeout(std::time::Duration::from_millis(100))
                    .await;
                return;
            }
        }
        // Ownership can change after commit. Durable recovery on the current
        // owner handles a full or absent mailbox without losing the source.
        let _ = sender.try_send(room.clone());
    }

    pub(crate) async fn join(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn subscription(observer: &ConfiguredRoomObserver, room: BareJid) -> RoomObservationSubscription {
    RoomObservationSubscription {
        plugin: observer.plugin.clone(),
        generation: observer.generation,
        identity: observer.identity.clone(),
        room,
    }
}
