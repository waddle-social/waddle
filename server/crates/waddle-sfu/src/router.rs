//! Routing one process's calls over several SFUs: the shared SFU and the
//! dedicated SFUs some tenants run.
//!
//! A call with a durable binding follows that SFU incarnation for its whole
//! life, regardless of the current manifest. Unbound calls use the owning
//! tenant's current SFU, as do account-scoped TURN requests. An unavailable
//! bound provider never silently falls back to a replacement. Callers hold
//! the router as their one `SfuService`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use jid::BareJid;

use crate::call::{
    CallBindingId, CallId, Identity, MediaCapabilities, ObservedCallSids, ParticipantRemovalCause,
    SessionBinding, SessionScopedTeardown, SidObservationDirection, SidObservationDisposition,
    TeardownDisposition,
};
use crate::config::{ApiSecret, WebsocketUrl};
use crate::error::SfuError;
use crate::livekit::{LiveKitSfu, LiveKitTeardownExecutor};
use crate::service::{
    LiveParticipantsFuture, ParticipantPreparationError, ParticipantPreparationFuture,
    ParticipantRegistrationExpectation, PendingMediaRetirement, ReconcileFuture,
    ReconcilePassSummary, SessionPublication, SfuReconciler, SfuService, SidEvidence,
    UnboundOccupantPolicy,
};
use crate::tenant_calls::CallRoomOwner;
use crate::token::{JoinToken, Jti};
use crate::turn::{TurnCredential, TurnEndpoint, TurnHost};
use crate::OccupancySessionGeneration;

/// One SFU, as the three views the server consumes: the synchronous service,
/// the async reconciler and the teardown executor.
#[derive(Clone)]
pub struct TenantSfu {
    pub service: Arc<dyn SfuService>,
    pub reconciler: Arc<dyn SfuReconciler>,
    pub teardown_executor: LiveKitTeardownExecutor,
}

impl TenantSfu {
    /// The views of one concrete SFU.
    pub fn new(sfu: Arc<LiveKitSfu>) -> Self {
        let teardown_executor = sfu.teardown_executor();
        Self {
            service: sfu.clone(),
            reconciler: sfu,
            teardown_executor,
        }
    }
}

impl std::fmt::Debug for TenantSfu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantSfu").finish_non_exhaustive()
    }
}

/// Current account-scoped TURN discovery routing. An unavailable tenant or
/// provider is not permission to use the shared SFU.
pub enum AccountSfuRoute {
    Dedicated(Arc<TenantSfu>),
    Shared,
    Unavailable,
}

/// The dedicated SFUs of the tenants that run one.
pub trait DedicatedSfus: Send + Sync + 'static {
    /// The dedicated SFU of the tenant that owns the room `owner` names
    /// (`None`: no parsable room, which belongs to the default tenant).
    fn for_room(&self, owner: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>>;

    /// The dedicated SFU of the tenant whose account `account` is.
    fn for_account(&self, account: &BareJid) -> Option<Arc<TenantSfu>>;

    /// The current account policy and endpoint, read from one routing
    /// snapshot. Implementations without tenant policy retain the legacy
    /// shared fallback for an account without a dedicated endpoint.
    fn account_route(&self, account: &BareJid) -> AccountSfuRoute {
        self.for_account(account)
            .map_or(AccountSfuRoute::Shared, AccountSfuRoute::Dedicated)
    }

    /// Every dedicated SFU currently served.
    fn all(&self) -> Vec<Arc<TenantSfu>>;
}

/// The projection rejected a conflicting live binding. Even presenting the
/// same durable identity cannot replace its already-installed provider.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("call {call_id} already has binding {installed}; refusing proposed route {proposed}")]
pub struct BindingRouteConflict {
    pub call_id: CallId,
    pub installed: CallBindingId,
    pub proposed: CallBindingId,
}

#[derive(Clone)]
struct BoundCallRoute {
    id: CallBindingId,
    // None is an authoritative reservation whose provider could not be
    // reconstructed. It is not the same as an absent binding.
    sfu: Option<Arc<TenantSfu>>,
}

#[derive(Default)]
struct BoundCallRoutes(DashMap<CallId, BoundCallRoute>, AtomicBool);

impl BoundCallRoutes {
    fn binding_required(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }
}

impl BoundCallRoutes {
    fn install(
        &self,
        call_id: CallId,
        binding_id: CallBindingId,
        sfu: Option<Arc<TenantSfu>>,
    ) -> Result<(), BindingRouteConflict> {
        self.install_or_replace(call_id, binding_id, sfu, None)
    }

    fn install_or_replace(
        &self,
        call_id: CallId,
        binding_id: CallBindingId,
        sfu: Option<Arc<TenantSfu>>,
        ended_id: Option<CallBindingId>,
    ) -> Result<(), BindingRouteConflict> {
        match self.0.entry(call_id) {
            Entry::Vacant(entry) => {
                if let Some(provider) = &sfu {
                    provider
                        .service
                        .project_call_binding(entry.key(), binding_id);
                }
                entry.insert(BoundCallRoute {
                    id: binding_id,
                    sfu,
                });
                Ok(())
            }
            Entry::Occupied(mut entry) => {
                let existing = entry.get();
                if Some(existing.id) == ended_id {
                    if let Some(provider) = &existing.sfu {
                        provider
                            .service
                            .release_call_binding(entry.key(), existing.id);
                    }
                    if let Some(provider) = &sfu {
                        provider
                            .service
                            .project_call_binding(entry.key(), binding_id);
                    }
                    entry.insert(BoundCallRoute {
                        id: binding_id,
                        sfu,
                    });
                    return Ok(());
                }
                let provider_changed = match (&existing.sfu, &sfu) {
                    (Some(a), Some(b)) => !Arc::ptr_eq(&a.service, &b.service),
                    _ => false,
                };
                if existing.id != binding_id || provider_changed {
                    return Err(BindingRouteConflict {
                        call_id: entry.key().clone(),
                        installed: existing.id,
                        proposed: binding_id,
                    });
                }
                if existing.sfu.is_none() {
                    if let Some(provider) = &sfu {
                        provider
                            .service
                            .project_call_binding(entry.key(), binding_id);
                    }
                    entry.get_mut().sfu = sfu;
                }
                Ok(())
            }
        }
    }

    fn get(&self, call_id: &CallId) -> Option<BoundCallRoute> {
        self.0.get(call_id).map(|route| route.value().clone())
    }

    fn exact(&self, call_id: &CallId, id: CallBindingId) -> Option<Arc<TenantSfu>> {
        self.get(call_id).filter(|route| route.id == id)?.sfu
    }

    fn release(&self, call_id: &CallId, id: CallBindingId) -> bool {
        let Entry::Occupied(entry) = self.0.entry(call_id.clone()) else {
            return false;
        };
        if entry.get().id != id {
            return false;
        }
        if let Some(provider) = &entry.get().sfu {
            provider.service.release_call_binding(call_id, id);
        }
        entry.remove();
        true
    }

    fn replace_ended(
        &self,
        call_id: CallId,
        ended_id: CallBindingId,
        new_id: CallBindingId,
        sfu: Option<Arc<TenantSfu>>,
    ) -> Result<(), BindingRouteConflict> {
        if ended_id == new_id {
            return Err(BindingRouteConflict {
                call_id,
                installed: ended_id,
                proposed: new_id,
            });
        }
        self.install_or_replace(call_id, new_id, sfu, Some(ended_id))
    }
}

fn current_sfu(
    shared: &Arc<TenantSfu>,
    dedicated: &dyn DedicatedSfus,
    call_id: &CallId,
) -> Arc<TenantSfu> {
    dedicated
        .for_room(CallRoomOwner::parse(call_id.as_str()).as_ref())
        .unwrap_or_else(|| Arc::clone(shared))
}

fn selected_sfu(
    shared: &Arc<TenantSfu>,
    dedicated: &dyn DedicatedSfus,
    routes: &BoundCallRoutes,
    call_id: &CallId,
) -> Option<Arc<TenantSfu>> {
    match routes.get(call_id) {
        Some(route) => route.sfu,
        None if !routes.binding_required() => Some(current_sfu(shared, dedicated, call_id)),
        None => None,
    }
}

/// The shared SFU and the dedicated SFUs behind one [`SfuService`] and one
/// [`SfuReconciler`].
///
/// Methods that name a call honor its projected durable binding before
/// consulting the current manifest; those that name only an
/// identity (TURN credentials) by the identity's account; those that name
/// only a token id ask every SFU; those with no subject at all
/// (`ws_url`, `turn_host`, `webhook_secret`) answer for the shared SFU.
pub struct SfuRouter {
    shared: Arc<TenantSfu>,
    dedicated: Arc<dyn DedicatedSfus>,
    routes: Arc<BoundCallRoutes>,
    shared_accepting: AtomicBool,
}

impl SfuRouter {
    pub fn new(shared: TenantSfu, dedicated: Arc<dyn DedicatedSfus>) -> Self {
        Self {
            shared: Arc::new(shared),
            dedicated,
            routes: Arc::new(BoundCallRoutes::default()),
            shared_accepting: AtomicBool::new(true),
        }
    }

    /// Production startup enables this before exposing the router. Only a
    /// durable admission or recovered binding may address a call afterward.
    pub fn require_durable_binding(&self) {
        self.routes.1.store(true, Ordering::Release);
    }

    /// A retained shared SFU is an anchor for legacy metadata methods only;
    /// it must not issue fresh unscoped TURN credentials after removal.
    pub fn set_shared_accepting(&self, accepting: bool) {
        self.shared_accepting.store(accepting, Ordering::Release);
    }

    /// Execute a prepared, already-authorized synchronous continuation under
    /// the exact route guard. The concrete service must not route back into
    /// this router while the guard is held.
    pub fn with_binding_service<T>(
        &self,
        call_id: &CallId,
        binding_id: CallBindingId,
        apply: impl FnOnce(Arc<dyn SfuService>) -> T,
    ) -> Option<T> {
        let route = self.routes.0.get(call_id)?;
        if route.id != binding_id {
            return None;
        }
        route
            .sfu
            .as_ref()
            .map(|provider| apply(Arc::clone(&provider.service)))
    }

    /// An admission authority uses this only to propose the provider of a
    /// fresh binding. A call-scoped operation must use the binding instead.
    pub fn current_sfu(&self, call_id: &CallId) -> Arc<TenantSfu> {
        current_sfu(&self.shared, self.dedicated.as_ref(), call_id)
    }

    /// Project a binding that the durable authority has accepted. The
    /// caller must serialize projection changes with its authoritative
    /// lifecycle transitions; this is not a durable admission decision.
    pub fn install_binding(
        &self,
        call_id: CallId,
        binding_id: CallBindingId,
        sfu: Arc<TenantSfu>,
    ) -> Result<(), BindingRouteConflict> {
        self.routes.install(call_id, binding_id, Some(sfu))
    }

    /// Project an accepted binding whose provider cannot be restored. A
    /// later successful recovery may resolve this exact binding, but until
    /// then no call-scoped operation can use the current manifest instead.
    pub fn install_unavailable_binding(
        &self,
        call_id: CallId,
        binding_id: CallBindingId,
    ) -> Result<(), BindingRouteConflict> {
        self.routes.install(call_id, binding_id, None)
    }

    pub fn binding_id(&self, call_id: &CallId) -> Option<CallBindingId> {
        self.routes.get(call_id).map(|route| route.id)
    }

    pub fn bound_sfu(&self, call_id: &CallId, id: CallBindingId) -> Option<Arc<TenantSfu>> {
        self.routes.exact(call_id, id)
    }

    /// Only remove the projection of the exact ended incarnation.
    pub fn release_binding(&self, call_id: &CallId, id: CallBindingId) -> bool {
        self.routes.release(call_id, id)
    }

    /// Replace a projection after the durable authority has proved the old
    /// incarnation ended. Compare-and-set the route rather than releasing it
    /// first, which would briefly expose the current-manifest fallback.
    pub fn replace_ended_binding(
        &self,
        call_id: CallId,
        ended_id: CallBindingId,
        new_id: CallBindingId,
        sfu: Option<Arc<TenantSfu>>,
    ) -> Result<(), BindingRouteConflict> {
        self.routes.replace_ended(call_id, ended_id, new_id, sfu)
    }

    /// A delayed event with a durable binding must not consult the secret
    /// for a newer incarnation or a different provider.
    pub fn webhook_secret_for_binding(
        &self,
        call_id: &CallId,
        id: CallBindingId,
    ) -> Option<ApiSecret> {
        self.bound_sfu(call_id, id)
            .map(|sfu| sfu.service.webhook_secret())
    }

    /// The executors of the same SFUs, for the durable teardown drain.
    pub fn teardown_executors(&self) -> CallTeardownExecutors {
        CallTeardownExecutors {
            shared: self.shared.teardown_executor.clone(),
            dedicated: Some(Arc::clone(&self.dedicated)),
            routes: Arc::clone(&self.routes),
        }
    }

    fn selected_sfu(&self, call_id: &CallId) -> Option<Arc<TenantSfu>> {
        selected_sfu(&self.shared, self.dedicated.as_ref(), &self.routes, call_id)
    }

    /// The service the call named by `call_id` lives on.
    fn service(&self, call_id: &CallId) -> Option<Arc<dyn SfuService>> {
        self.selected_sfu(call_id)
            .map(|sfu| Arc::clone(&sfu.service))
    }

    /// Keep a call-scoped synchronous operation pinned to its selected
    /// incarnation for the duration of that operation.
    fn with_service<T>(
        &self,
        call_id: &CallId,
        apply: impl FnOnce(&dyn SfuService) -> T,
    ) -> Option<T> {
        if let Some(route) = self.routes.0.get(call_id) {
            return route
                .sfu
                .as_ref()
                .map(|provider| apply(provider.service.as_ref()));
        }
        if self.routes.binding_required() {
            return None;
        }
        Some(apply(self.current_sfu(call_id).service.as_ref()))
    }

    fn snapshot_call_route(
        &self,
        call_id: &CallId,
    ) -> (Option<CallBindingId>, Option<Arc<TenantSfu>>) {
        match self.routes.get(call_id) {
            Some(route) => (Some(route.id), route.sfu),
            None if !self.routes.binding_required() => (None, Some(self.current_sfu(call_id))),
            None => (None, None),
        }
    }

    fn route_is_current(
        &self,
        call_id: &CallId,
        id: Option<CallBindingId>,
        provider: &TenantSfu,
    ) -> bool {
        let (current_id, current) = self.snapshot_call_route(call_id);
        current_id == id && current.is_some_and(|sfu| Arc::ptr_eq(&sfu.service, &provider.service))
    }

    /// Keep the binding's projection entry guarded through the synchronous
    /// participant CAS so a different incarnation cannot receive an old
    /// expectation, even if both use the same physical SFU.
    fn with_expected_service<T>(
        &self,
        call_id: &CallId,
        expected: ParticipantRegistrationExpectation,
        apply: impl FnOnce(&dyn SfuService) -> T,
    ) -> Option<T> {
        if let Some(route) = self.routes.0.get(call_id) {
            if expected.call_binding_id != Some(route.id) {
                return None;
            }
            return route.sfu.as_ref().map(|sfu| apply(sfu.service.as_ref()));
        }
        if expected.call_binding_id.is_some() || self.routes.binding_required() {
            return None;
        }
        // The legacy unbound route is intentionally unchanged.
        Some(apply(self.current_sfu(call_id).service.as_ref()))
    }

    fn account_service(&self, identity: &Identity) -> Option<Arc<dyn SfuService>> {
        match self.dedicated.account_route(&identity.as_jid().to_bare()) {
            AccountSfuRoute::Dedicated(sfu) => Some(Arc::clone(&sfu.service)),
            AccountSfuRoute::Shared => self
                .shared_accepting
                .load(Ordering::Acquire)
                .then(|| Arc::clone(&self.shared.service)),
            AccountSfuRoute::Unavailable => None,
        }
    }

    fn every_sfu(&self) -> Vec<Arc<TenantSfu>> {
        let mut providers = vec![Arc::clone(&self.shared)];
        let current = self.dedicated.all();
        let retained: Vec<_> = self
            .routes
            .0
            .iter()
            .filter_map(|route| route.sfu.clone())
            .collect();
        for candidate in current.into_iter().chain(retained) {
            if !providers
                .iter()
                .any(|sfu| Arc::ptr_eq(&sfu.service, &candidate.service))
            {
                providers.push(candidate);
            }
        }
        providers
    }
}

impl std::fmt::Debug for SfuRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SfuRouter").finish_non_exhaustive()
    }
}

impl SfuService for SfuRouter {
    fn call_binding_id(&self, call_id: &CallId) -> Option<CallBindingId> {
        self.binding_id(call_id)
    }
    fn pending_media_retirements(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        self.with_service(call_id, |sfu| {
            sfu.pending_media_retirements(call_id, identity)
        })
        .unwrap_or_default()
    }

    fn pending_participant_removals(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        self.with_service(call_id, |sfu| {
            sfu.pending_participant_removals(call_id, identity)
        })
        .unwrap_or_default()
    }

    fn acknowledge_media_retirement(&self, receipt: &PendingMediaRetirement) {
        // The receipt names its call through its intent.
        if let Some(binding_id) = receipt.intent.binding_id {
            let _ = self.with_binding_service(&receipt.intent.call_id, binding_id, |sfu| {
                sfu.acknowledge_media_retirement(receipt)
            });
        } else if !self.routes.binding_required() {
            let _ = self.with_service(&receipt.intent.call_id, |sfu| {
                sfu.acknowledge_media_retirement(receipt)
            });
        }
    }

    fn issue_join_token(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) -> Result<JoinToken, SfuError> {
        self.with_service(call_id, |sfu| {
            sfu.issue_join_token(call_id, identity, capabilities)
        })
        .ok_or(SfuError::BindingUnavailable)?
    }

    fn issue_join_token_with_ttl(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
        ttl_cap: Option<Duration>,
    ) -> Result<JoinToken, SfuError> {
        self.with_service(call_id, |sfu| {
            sfu.issue_join_token_with_ttl(call_id, identity, capabilities, ttl_cap)
        })
        .ok_or(SfuError::BindingUnavailable)?
    }

    fn active_calls(&self) -> Vec<CallId> {
        // An accepted binding is still active even when its provider is
        // temporarily unavailable or the local participant registry is empty.
        let mut calls: HashSet<_> = self
            .routes
            .0
            .iter()
            .map(|route| route.key().clone())
            .collect();
        for sfu in self.every_sfu() {
            calls.extend(sfu.service.active_calls().into_iter().filter(|call_id| {
                self.service(call_id)
                    .is_some_and(|selected| Arc::ptr_eq(&selected, &sfu.service))
            }));
        }
        calls.into_iter().collect()
    }

    fn participant_registration_expectation(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<ParticipantRegistrationExpectation> {
        let (binding_id, provider) = self.snapshot_call_route(call_id);
        let mut expected = provider?
            .service
            .participant_registration_expectation(call_id, identity)?;
        expected.call_binding_id = binding_id;
        Some(expected)
    }

    fn prepare_participant_registration<'a>(
        &'a self,
        call_id: &'a CallId,
        identity: &'a Identity,
    ) -> ParticipantPreparationFuture<'a> {
        let (binding_id, provider) = self.snapshot_call_route(call_id);
        Box::pin(async move {
            let provider = provider.ok_or(ParticipantPreparationError::ProviderUnavailable)?;
            let mut expected = provider
                .service
                .prepare_participant_registration(call_id, identity)
                .await?;
            if !self.route_is_current(call_id, binding_id, &provider) {
                return Err(ParticipantPreparationError::Superseded);
            }
            expected.call_binding_id = binding_id;
            Ok(expected)
        })
    }

    fn issue_join_token_with_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
        session: &SessionBinding,
        occupant: OccupancySessionGeneration,
        expected: ParticipantRegistrationExpectation,
    ) -> Result<Option<JoinToken>, SfuError> {
        self.with_expected_service(call_id, expected, |sfu| {
            sfu.issue_join_token_with_session(
                call_id,
                identity,
                capabilities,
                session,
                occupant,
                expected,
            )
        })
        .unwrap_or(Ok(None))
    }

    fn issue_join_token_with_session_ttl(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
        publication: SessionPublication<'_>,
        ttl_cap: Option<Duration>,
    ) -> Result<Option<JoinToken>, SfuError> {
        self.with_expected_service(call_id, publication.expected, |sfu| {
            sfu.issue_join_token_with_session_ttl(
                call_id,
                identity,
                capabilities,
                publication,
                ttl_cap,
            )
        })
        .unwrap_or(Ok(None))
    }

    fn rollback_participant_registration(
        &self,
        call_id: &CallId,
        identity: &Identity,
        expected: ParticipantRegistrationExpectation,
    ) -> SessionScopedTeardown {
        self.with_expected_service(call_id, expected, |sfu| {
            sfu.rollback_participant_registration(call_id, identity, expected)
        })
        .unwrap_or(SessionScopedTeardown::SessionMismatch)
    }

    fn issue_turn_credentials(&self, identity: &Identity) -> Result<TurnCredential, SfuError> {
        self.account_service(identity)
            .ok_or(SfuError::BindingUnavailable)?
            .issue_turn_credentials(identity)
    }

    fn issue_turn_credentials_with_endpoint(
        &self,
        identity: &Identity,
    ) -> Result<(TurnCredential, Option<TurnEndpoint>), SfuError> {
        let (credential, endpoint) = self
            .account_service(identity)
            .ok_or(SfuError::BindingUnavailable)?
            .issue_turn_credentials_with_endpoint(identity)?;
        let endpoint = endpoint.ok_or(SfuError::BindingUnavailable)?;
        Ok((credential, Some(endpoint)))
    }

    fn register_call_participant(&self, call_id: &CallId, identity: &Identity) {
        let _ = self.with_service(call_id, |sfu| {
            sfu.register_call_participant(call_id, identity);
        });
    }

    fn register_call_participant_observed(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: &ObservedCallSids,
    ) -> SidObservationDisposition {
        self.with_service(call_id, |sfu| {
            sfu.register_call_participant_observed(call_id, identity, observed_sids)
        })
        .unwrap_or(SidObservationDisposition::RoomRotationPending)
    }

    fn has_call_participant(&self, call_id: &CallId, identity: &Identity) -> bool {
        self.with_service(call_id, |sfu| sfu.has_call_participant(call_id, identity))
            .unwrap_or(false)
    }

    fn participant_registered_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        self.with_service(call_id, |sfu| {
            sfu.participant_registered_at(call_id, identity)
        })
        .flatten()
    }

    fn participant_last_minted_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        self.with_service(call_id, |sfu| {
            sfu.participant_last_minted_at(call_id, identity)
        })
        .flatten()
    }

    fn register_call_participant_with_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
        session: &SessionBinding,
        occupant: OccupancySessionGeneration,
    ) {
        let _ = self.with_service(call_id, |sfu| {
            sfu.register_call_participant_with_session(call_id, identity, session, occupant);
        });
    }

    fn participant_session_binding(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<SessionBinding> {
        self.with_service(call_id, |sfu| {
            sfu.participant_session_binding(call_id, identity)
        })
        .flatten()
    }

    fn participant_occupant_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<OccupancySessionGeneration> {
        self.with_service(call_id, |sfu| {
            sfu.participant_occupant_session(call_id, identity)
        })
        .flatten()
    }

    fn unregister_call_participant_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: Option<&SessionBinding>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        self.with_service(call_id, |sfu| {
            sfu.unregister_call_participant_if_session_matches(
                call_id,
                identity,
                presented,
                observed_sids,
            )
        })
        .unwrap_or(SessionScopedTeardown::SessionMismatch)
    }

    fn unregister_call_participant_if_occupant_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: OccupancySessionGeneration,
        unbound: UnboundOccupantPolicy,
        sid: SidEvidence<'_>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        self.with_service(call_id, |sfu| {
            sfu.unregister_call_participant_if_occupant_matches(
                call_id,
                identity,
                presented,
                unbound,
                sid,
                observed_sids,
            )
        })
        .unwrap_or(SessionScopedTeardown::SessionMismatch)
    }

    fn unregister_call_participant(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        self.with_service(call_id, |sfu| {
            sfu.unregister_call_participant(call_id, identity, observed_sids)
        })
        .unwrap_or(TeardownDisposition::StaleSid)
    }

    fn unregister_call_participant_for_removal(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        cause: ParticipantRemovalCause,
    ) -> TeardownDisposition {
        self.with_service(call_id, |sfu| {
            sfu.unregister_call_participant_for_removal(call_id, identity, observed_sids, cause)
        })
        .unwrap_or(TeardownDisposition::StaleSid)
    }

    fn revoke_issued_token(&self, call_id: &CallId, identity: &Identity, jti: &Jti) {
        let _ = self.with_service(call_id, |sfu| {
            sfu.revoke_issued_token(call_id, identity, jti);
        });
    }

    fn note_participant_left_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: Option<&SessionBinding>,
    ) -> SessionScopedTeardown {
        self.with_service(call_id, |sfu| {
            sfu.note_participant_left_if_session_matches(
                call_id,
                identity,
                observed_sids,
                presented,
            )
        })
        .unwrap_or(SessionScopedTeardown::SessionMismatch)
    }

    fn note_participant_left_if_occupant_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: OccupancySessionGeneration,
        unbound: UnboundOccupantPolicy,
        sid: SidEvidence<'_>,
    ) -> SessionScopedTeardown {
        self.with_service(call_id, |sfu| {
            sfu.note_participant_left_if_occupant_matches(
                call_id,
                identity,
                observed_sids,
                presented,
                unbound,
                sid,
            )
        })
        .unwrap_or(SessionScopedTeardown::SessionMismatch)
    }

    fn note_participant_left(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        self.with_service(call_id, |sfu| {
            sfu.note_participant_left(call_id, identity, observed_sids)
        })
        .unwrap_or(TeardownDisposition::StaleSid)
    }

    fn observe_call_participant_sids(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        direction: SidObservationDirection,
    ) -> SidObservationDisposition {
        let unavailable = match direction {
            SidObservationDirection::Join => SidObservationDisposition::RoomRotationPending,
            SidObservationDirection::Leave => SidObservationDisposition::StaleSid,
        };
        self.with_service(call_id, |sfu| {
            sfu.observe_call_participant_sids(call_id, identity, observed_sids, direction)
        })
        .unwrap_or(unavailable)
    }

    fn update_participant_capabilities(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) {
        let _ = self.with_service(call_id, |sfu| {
            sfu.update_participant_capabilities(call_id, identity, capabilities);
        });
    }

    fn is_revoked(&self, jti: &Jti) -> bool {
        // A token id carries no room; ids are random and unique to the SFU
        // that minted them, so only the minting SFU can know it.
        self.every_sfu()
            .iter()
            .any(|sfu| sfu.service.is_revoked(jti))
    }

    fn ws_url(&self) -> &WebsocketUrl {
        self.shared.service.ws_url()
    }

    fn turn_host(&self) -> TurnHost {
        self.shared.service.turn_host()
    }

    fn webhook_secret(&self) -> ApiSecret {
        self.shared.service.webhook_secret()
    }

    fn webhook_secret_for_room(&self, owner: Option<&CallRoomOwner>) -> ApiSecret {
        match self.dedicated.for_room(owner) {
            Some(sfu) => sfu.service.webhook_secret(),
            None => self.shared.service.webhook_secret(),
        }
    }

    fn webhook_secret_for_call(&self, call_id: &CallId) -> Option<ApiSecret> {
        self.with_service(call_id, |sfu| sfu.webhook_secret())
    }

    fn turn_endpoint(&self, identity: &Identity) -> Option<TurnEndpoint> {
        self.account_service(identity)?.turn_endpoint(identity)
    }

    fn discover_turn_endpoint(
        &self,
        identity: &Identity,
    ) -> Result<Option<TurnEndpoint>, SfuError> {
        self.turn_endpoint(identity)
            .map(Some)
            .ok_or(SfuError::BindingUnavailable)
    }

    fn participants_for_call(&self, call_id: &CallId) -> Vec<Identity> {
        self.with_service(call_id, |sfu| sfu.participants_for_call(call_id))
            .unwrap_or_default()
    }
}

impl SfuReconciler for SfuRouter {
    fn reconcile_active_calls(&self, grace: Duration) -> ReconcileFuture<'_> {
        self.reconcile_active_calls_matching(grace, Arc::new(|_| true))
    }

    fn reconcile_active_calls_matching<'a>(
        &'a self,
        grace: Duration,
        includes: Arc<dyn Fn(&CallId) -> bool + Send + Sync>,
    ) -> ReconcileFuture<'a> {
        // The provider's async listings may outlive an incarnation. Capture
        // exact IDs before any provider I/O and require each inclusion to
        // still name the same incarnation, even when the SFU did not change.
        let bindings_at_start: Arc<HashMap<_, _>> = Arc::new(
            self.routes
                .0
                .iter()
                .map(|route| (route.key().clone(), route.id))
                .collect(),
        );
        let providers = self.every_sfu();
        Box::pin(async move {
            let mut total = ReconcilePassSummary::default();
            for provider in providers {
                // A retained SFU can list the same room as its replacement.
                // Apply the route restriction inside the provider before it
                // adopts any participants or clears stale entries, not just
                // when collecting the returned sweeps.
                let shared = Arc::clone(&self.shared);
                let dedicated = Arc::clone(&self.dedicated);
                let routes = Arc::clone(&self.routes);
                let service = Arc::clone(&provider.service);
                let includes = Arc::clone(&includes);
                let bindings_at_start = Arc::clone(&bindings_at_start);
                let selected: Arc<dyn Fn(&CallId) -> bool + Send + Sync> = Arc::new(move |id| {
                    if !includes(id) {
                        return false;
                    }
                    let selected = match routes.get(id) {
                        Some(route) if bindings_at_start.get(id) == Some(&route.id) => route.sfu,
                        None if !routes.binding_required()
                            && !bindings_at_start.contains_key(id) =>
                        {
                            Some(current_sfu(&shared, dedicated.as_ref(), id))
                        }
                        _ => None,
                    };
                    selected.is_some_and(|sfu| Arc::ptr_eq(&sfu.service, &service))
                });
                let pass = provider
                    .reconciler
                    .reconcile_active_calls_matching(grace, Arc::clone(&selected))
                    .await;
                total
                    .swept
                    .extend(pass.swept.into_iter().filter(|(id, _)| selected(id)));
                total.rooms_examined += pass.rooms_examined;
                total.rooms_adopted += pass.rooms_adopted;
                total.rooms_swept += pass.rooms_swept;
                total.occupancy_failures += pass.occupancy_failures;
                total.foreign_rooms_dropped += pass.foreign_rooms_dropped;
            }
            total
        })
    }

    fn live_participants<'a>(&'a self, call_id: &'a CallId) -> LiveParticipantsFuture<'a> {
        let (binding_id, provider) = self.snapshot_call_route(call_id);
        Box::pin(async move {
            let provider = provider?;
            let participants = provider.reconciler.live_participants(call_id).await;
            // Do not publish an observation for a binding that ended while
            // its asynchronous provider query was in flight.
            if !self.route_is_current(call_id, binding_id, &provider) {
                return None;
            }
            participants
        })
    }
}

/// The admin executors of the shared SFU and the dedicated SFUs, for the
/// durable teardown drain: an intent runs on the SFU its call lives on.
#[derive(Clone)]
pub struct CallTeardownExecutors {
    shared: LiveKitTeardownExecutor,
    dedicated: Option<Arc<dyn DedicatedSfus>>,
    routes: Arc<BoundCallRoutes>,
}

impl CallTeardownExecutors {
    /// The executor of the SFU that holds `call_id`.
    pub fn for_call(&self, call_id: &CallId) -> Option<LiveKitTeardownExecutor> {
        if let Some(route) = self.routes.get(call_id) {
            return route.sfu.map(|sfu| sfu.teardown_executor.clone());
        }
        if self.routes.binding_required() {
            return None;
        }
        Some(
            self.dedicated
                .as_ref()
                .and_then(|dedicated| {
                    dedicated.for_room(CallRoomOwner::parse(call_id.as_str()).as_ref())
                })
                .map_or_else(|| self.shared.clone(), |sfu| sfu.teardown_executor.clone()),
        )
    }

    /// Resolve only the exact durable incarnation on the intent, never a
    /// different call that reused the room name or an unbound fallback.
    pub fn for_binding(
        &self,
        call_id: &CallId,
        id: CallBindingId,
    ) -> Option<LiveKitTeardownExecutor> {
        self.routes
            .exact(call_id, id)
            .map(|sfu| sfu.teardown_executor.clone())
    }
}

impl From<LiveKitTeardownExecutor> for CallTeardownExecutors {
    /// A deployment with only the shared SFU.
    fn from(shared: LiveKitTeardownExecutor) -> Self {
        Self {
            shared,
            dedicated: None,
            routes: Arc::new(BoundCallRoutes::default()),
        }
    }
}
