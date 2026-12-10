//! Supervised installation actors. Room mailboxes carry bounded wake hints;
//! committed database work, not notification delivery, determines progress.
use crate::ingress_uow::IngressUowError;
use crate::ingress_uow::ObservationError;
mod actor;
mod capability;
mod publication;
mod scheduler;
mod telemetry;

use crate::ingress_uow::{initialize_room_observations, RoomObservationRepository, Settle};
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_extensions::TenantExtensionRuntime;
use jid::BareJid;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::{ConfiguredRoomObserver, PluginId, RoomObservationSubscription};
use waddle_xmpp::muc::room_actor::{
    NotifyRoomExtensions, RoomExtensionSubscriber, SubscribeRoomExtension,
};
use waddle_xmpp::muc::room_registry_actor::GetRoom;

/// How long a tenant whose observers failed to start waits for the next try.
const OBSERVER_RECONCILE_RETRY: Duration = Duration::from_secs(5);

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

impl ObservationRuntimeError {
    /// A transient database conflict that a later attempt can get past.
    fn is_retryable(&self) -> bool {
        match self {
            Self::Ingress(error) => error.retry_class().is_retryable(),
            Self::Store(ObservationError::RetryableDatabase(class)) => class.is_retryable(),
            Self::Store(ObservationError::Timeout) | Self::AdmissionDeferred => true,
            _ => false,
        }
    }
}

/// Create the observer store, waiting out the transient write conflicts a
/// rolling deploy raises while another replica holds the shared database.
async fn initialize_store_with_retry(db: &crate::db::Database) -> Result<(), ObservationError> {
    const ATTEMPTS: u32 = 30;
    let mut delay = Duration::from_millis(50);
    for attempt in 1..=ATTEMPTS {
        match initialize_room_observations(db).await {
            Err(ObservationError::RetryableDatabase(class))
                if class.is_retryable() && attempt < ATTEMPTS =>
            {
                tracing::warn!(attempt, "room observation store is busy; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            result => return result,
        }
    }
    unreachable!("the last attempt returns from the loop")
}

/// The installation observer actors of every tenant that runs a runtime,
/// kept in line with the tenants' extension runtimes: a tenant's observers
/// start when its runtime appears, stop when the runtime goes, and restart
/// when the runtime is rebuilt. Tenants never share an actor, so one tenant's
/// change leaves every other tenant's observers running.
pub(crate) struct RoomObservationActors {
    tenants: Mutex<HashMap<TenantId, TenantObservers>>,
    /// Serializes passes that start and stop tenants' actors.
    reconcile: tokio::sync::Mutex<()>,
    process_limit: Arc<Semaphore>,
    cancellation: CancellationToken,
    /// The task that follows the tenants' runtimes.
    watcher: TaskTracker,
}

/// The observers one runtime runs.
struct TenantObservers {
    /// The runtime these observers belong to: a rebuilt runtime is another
    /// `Arc`, and replaces them.
    runtime: Arc<TenantExtensionRuntime>,
    mailboxes: HashMap<PluginId, (ConfiguredRoomObserver, mpsc::Sender<BareJid>)>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl TenantObservers {
    async fn stop(self) {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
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

/// Record `runtime`'s configured observers on `authority`, the ingress
/// authority of its tenant, whose database their work rows are on.
pub(crate) async fn sync_configured_observers(
    authority: &crate::ingress::IngressAuthority,
    runtime: &TenantExtensionRuntime,
) -> Result<(), ObservationRuntimeError> {
    let configured = runtime.manager().configured_room_observers();
    if configured.is_empty() {
        return Ok(());
    }
    let muc_domain = runtime.muc_domain();
    crate::ingress_uow::run_with_retry(5, || {
        let muc_domain = muc_domain.clone();
        let configured = configured.clone();
        authority.observation_write(move |write| {
            RoomObservationRepository::sync_configured_in_write(
                write.transaction_mut(),
                &muc_domain,
                &configured,
                crate::time::now_ms(),
            )?;
            Ok(Settle::Commit(()))
        })
    })
    .await
    .map_err(|error| ObservationRuntimeError::Ingress(error.last_error))
}

impl RoomObservationActors {
    /// Initialize the observer store, start the observers of every tenant
    /// that runs one, bind them to the ingress authority, and follow the
    /// tenants' runtimes from then on.
    pub(crate) async fn start(state: &Arc<WebSocketState>) -> Result<(), ObservationRuntimeError> {
        // Source freshness is shared across replicas. Even a node with no
        // local observers must invalidate old results on accepted edits or
        // retractions, so it initializes the store and binds an empty service.
        let global = state.deps.app_state.db_pool.global();
        initialize_store_with_retry(global).await?;
        // One set of actors serves every tenant, so it binds to and stops
        // with the default tenant's authority; it is bound to each tenant's
        // own once tenants get their own (ADR-0022).
        let authority = state.ingress_for(&state.default_tenant());
        let actors = Arc::new(Self {
            tenants: Mutex::new(HashMap::new()),
            reconcile: tokio::sync::Mutex::new(()),
            process_limit: Arc::new(Semaphore::new(32)),
            cancellation: authority.observation_cancellation(),
            watcher: TaskTracker::new(),
        });
        // Subscribe before the first pass: a runtime change that lands after
        // it is read raises the signal, and the pass is idempotent.
        let mut changes = state.deps.protocol.extensions.subscribe_changes();
        // A transient conflict must not abort startup: the follower below
        // retries the tenant. Only a failure no retry can fix stops it.
        let first_failures = actors.reconcile_runtimes(state).await;
        for (tenant_id, error) in &first_failures {
            if !error.is_retryable() {
                tracing::error!(%tenant_id, %error, "failed to start the tenant's room observers");
            }
        }
        if let Some(position) = first_failures
            .iter()
            .position(|(_, error)| !error.is_retryable())
        {
            return Err(first_failures
                .into_iter()
                .nth(position)
                .expect("position is in range")
                .1);
        }
        for (tenant_id, error) in &first_failures {
            tracing::warn!(%tenant_id, %error, "failed to start the tenant's room observers; retrying");
        }
        authority.bind_room_observers(Arc::clone(&actors));
        let state = Arc::downgrade(state);
        let follower = Arc::clone(&actors);
        actors.watcher.spawn(async move {
            let mut retry = !first_failures.is_empty();
            loop {
                tokio::select! {
                    () = follower.cancellation.cancelled() => break,
                    changed = changes.changed() => if changed.is_err() { break },
                    () = tokio::time::sleep(OBSERVER_RECONCILE_RETRY), if retry => {}
                }
                let Some(state) = state.upgrade() else { break };
                let failures = follower.reconcile_runtimes(&state).await;
                for (tenant_id, error) in &failures {
                    tracing::warn!(%tenant_id, %error, "failed to reconcile the tenant's room observers; retrying");
                }
                retry = !failures.is_empty();
            }
        });
        Ok(())
    }

    /// Bring the running observers in line with the runtimes that serve now:
    /// stop those of a removed or rebuilt runtime, then start those of a
    /// runtime that has none. Returns the tenants whose observers could not
    /// be started; they are tried again by the next pass.
    pub(crate) async fn reconcile_runtimes(
        &self,
        state: &Arc<WebSocketState>,
    ) -> Vec<(TenantId, ObservationRuntimeError)> {
        let _guard = self.reconcile.lock().await;
        let serving: HashMap<TenantId, Arc<TenantExtensionRuntime>> = state
            .deps
            .protocol
            .extensions
            .runtimes()
            .into_iter()
            .map(|runtime| (runtime.tenant_id().clone(), runtime))
            .collect();
        let stale: Vec<TenantObservers> = {
            let mut tenants = self
                .tenants
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            let gone: Vec<TenantId> = tenants
                .iter()
                .filter(|(tenant_id, observers)| {
                    !serving
                        .get(*tenant_id)
                        .is_some_and(|runtime| Arc::ptr_eq(runtime, &observers.runtime))
                })
                .map(|(tenant_id, _)| tenant_id.clone())
                .collect();
            gone.iter().filter_map(|id| tenants.remove(id)).collect()
        };
        // A replaced generation's actors are gone before the next one's rows
        // are written, so two generations never run side by side.
        for observers in stale {
            observers.stop().await;
        }
        let missing: Vec<_> = {
            let tenants = self
                .tenants
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            serving
                .into_iter()
                .filter(|(tenant_id, _)| !tenants.contains_key(tenant_id))
                .collect()
        };
        let mut failures = Vec::new();
        for (tenant_id, runtime) in missing {
            match self.start_tenant(state, &runtime).await {
                Ok(observers) => {
                    self.tenants
                        .lock()
                        .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
                        .insert(tenant_id, observers);
                }
                Err(error) => failures.push((tenant_id, error)),
            }
        }
        failures
    }

    /// Record `runtime`'s configured observers and start one actor for each.
    async fn start_tenant(
        &self,
        state: &Arc<WebSocketState>,
        runtime: &Arc<TenantExtensionRuntime>,
    ) -> Result<TenantObservers, ObservationRuntimeError> {
        let configured = runtime.manager().configured_room_observers();
        let muc_domain = runtime.muc_domain();
        let authority = state.ingress_for(
            &state
                .tenant_by_id(runtime.tenant_id())
                .unwrap_or_else(|| state.default_tenant()),
        );
        sync_configured_observers(&authority, runtime).await?;
        let stop = self.cancellation.child_token();
        let tasks = TaskTracker::new();
        let mut mailboxes = HashMap::new();
        for observer in configured {
            let (sender, receiver) = mpsc::channel(128);
            mailboxes.insert(observer.plugin.clone(), (observer.clone(), sender));
            tasks.spawn(actor::run(
                Arc::downgrade(state),
                muc_domain.clone(),
                observer,
                receiver,
                self.process_limit.clone(),
                stop.clone(),
            ));
        }
        Ok(TenantObservers {
            runtime: Arc::clone(runtime),
            mailboxes,
            stop,
            tasks,
        })
    }

    pub(crate) async fn notify_room(
        &self,
        state: &WebSocketState,
        room: &BareJid,
        plugin: &PluginId,
    ) {
        // The observer that wakes is the one of the tenant hosting the room.
        let Some((tenant_id, manager)) = room_observer_manager(state, room) else {
            return;
        };
        let (observer, sender) = {
            let tenants = self
                .tenants
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            // Observers of a runtime that is being replaced take no wake-up;
            // durable recovery reaches the rooms through its successor.
            let Some(observers) = tenants
                .get(&tenant_id)
                .filter(|observers| Arc::ptr_eq(observers.runtime.manager(), &manager))
            else {
                return;
            };
            let Some((observer, sender)) = observers.mailboxes.get(plugin) else {
                return;
            };
            (observer.clone(), sender.clone())
        };
        if !observer.scope.includes(room) {
            return;
        }
        let subscription = subscription(&observer, room.clone());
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
        self.watcher.close();
        self.watcher.wait().await;
        let _guard = self.reconcile.lock().await;
        let tenants: Vec<_> = self
            .tenants
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .drain()
            .map(|(_, observers)| observers)
            .collect();
        for observers in tenants {
            observers.stop().await;
        }
    }

    /// The generations of the observer actors that run for each tenant that
    /// runs any.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn running_observers(&self) -> std::collections::BTreeMap<TenantId, Vec<u64>> {
        let tenants = self
            .tenants
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        tenants
            .iter()
            .filter_map(|(tenant_id, observers)| {
                let mut generations: Vec<u64> = observers
                    .mailboxes
                    .values()
                    .filter(|(_, sender)| !sender.is_closed())
                    .map(|(observer, _)| observer.generation.get())
                    .collect();
                generations.sort_unstable();
                (!generations.is_empty()).then(|| (tenant_id.clone(), generations))
            })
            .collect()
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
