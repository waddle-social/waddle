//! Routing one process's calls over several SFUs: the shared SFU and the
//! dedicated SFUs some tenants run.
//!
//! A call lives on exactly one SFU for its whole life, and which one is a pure
//! function of the room name (or, for TURN, the account): the tenant the room
//! belongs to, and that tenant's SFU. [`SfuRouter`] applies that function in
//! front of every [`SfuService`] method, so token minting, TURN credentials,
//! registry counting, teardown and webhook handling can never disagree about
//! which SFU a call is on. Callers hold the router as their one `SfuService`.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use jid::BareJid;

use crate::call::{
    CallId, Identity, MediaCapabilities, ObservedCallSids, SessionBinding, SessionScopedTeardown,
    SidObservationDirection, SidObservationDisposition, TeardownDisposition,
};
use crate::config::{ApiSecret, WebsocketUrl};
use crate::error::SfuError;
use crate::livekit::{LiveKitSfu, LiveKitTeardownExecutor};
use crate::service::{
    LiveParticipantsFuture, ParticipantPreparationFuture, ParticipantRegistrationExpectation,
    PendingMediaRetirement, ReconcileFuture, ReconcilePassSummary, SessionPublication,
    SfuReconciler, SfuService, SidEvidence, UnboundOccupantPolicy,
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

/// The dedicated SFUs of the tenants that run one. A tenant not answered here
/// uses the shared SFU.
pub trait DedicatedSfus: Send + Sync + 'static {
    /// The dedicated SFU of the tenant that owns the room `owner` names
    /// (`None`: no parsable room, which belongs to the default tenant).
    fn for_room(&self, owner: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>>;

    /// The dedicated SFU of the tenant whose account `account` is.
    fn for_account(&self, account: &BareJid) -> Option<Arc<TenantSfu>>;

    /// Every dedicated SFU currently served.
    fn all(&self) -> Vec<Arc<TenantSfu>>;
}

/// The shared SFU and the dedicated SFUs behind one [`SfuService`] and one
/// [`SfuReconciler`].
///
/// Methods that name a call route by its room; those that name only an
/// identity (TURN credentials) by the identity's account; those that name
/// only a token id ask every SFU; those with no subject at all
/// (`ws_url`, `turn_host`, `webhook_secret`) answer for the shared SFU.
pub struct SfuRouter {
    shared: TenantSfu,
    dedicated: Arc<dyn DedicatedSfus>,
}

impl SfuRouter {
    pub fn new(shared: TenantSfu, dedicated: Arc<dyn DedicatedSfus>) -> Self {
        Self { shared, dedicated }
    }

    /// The executors of the same SFUs, for the durable teardown drain.
    pub fn teardown_executors(&self) -> CallTeardownExecutors {
        CallTeardownExecutors {
            shared: self.shared.teardown_executor.clone(),
            dedicated: Some(Arc::clone(&self.dedicated)),
        }
    }

    fn tenant_sfu(&self, call_id: &CallId) -> Option<Arc<TenantSfu>> {
        self.dedicated
            .for_room(CallRoomOwner::parse(call_id.as_str()).as_ref())
    }

    /// The service the call named by `call_id` lives on.
    fn service(&self, call_id: &CallId) -> Arc<dyn SfuService> {
        self.tenant_sfu(call_id).map_or_else(
            || Arc::clone(&self.shared.service),
            |sfu| Arc::clone(&sfu.service),
        )
    }

    fn account_service(&self, identity: &Identity) -> Arc<dyn SfuService> {
        self.dedicated
            .for_account(&identity.as_jid().to_bare())
            .map_or_else(
                || Arc::clone(&self.shared.service),
                |sfu| Arc::clone(&sfu.service),
            )
    }

    fn reconciler(&self, call_id: &CallId) -> Arc<dyn SfuReconciler> {
        self.tenant_sfu(call_id).map_or_else(
            || Arc::clone(&self.shared.reconciler),
            |sfu| Arc::clone(&sfu.reconciler),
        )
    }

    fn every_service(&self) -> Vec<Arc<dyn SfuService>> {
        std::iter::once(Arc::clone(&self.shared.service))
            .chain(
                self.dedicated
                    .all()
                    .into_iter()
                    .map(|sfu| Arc::clone(&sfu.service)),
            )
            .collect()
    }
}

impl std::fmt::Debug for SfuRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SfuRouter").finish_non_exhaustive()
    }
}

impl SfuService for SfuRouter {
    fn pending_media_retirements(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        self.service(call_id)
            .pending_media_retirements(call_id, identity)
    }

    fn acknowledge_media_retirement(&self, receipt: &PendingMediaRetirement) {
        // The receipt names its call through its intent.
        self.service(&receipt.intent.call_id)
            .acknowledge_media_retirement(receipt);
    }

    fn issue_join_token(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) -> Result<JoinToken, SfuError> {
        self.service(call_id)
            .issue_join_token(call_id, identity, capabilities)
    }

    fn issue_join_token_with_ttl(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
        ttl_cap: Option<Duration>,
    ) -> Result<JoinToken, SfuError> {
        self.service(call_id)
            .issue_join_token_with_ttl(call_id, identity, capabilities, ttl_cap)
    }

    fn active_calls(&self) -> Vec<CallId> {
        let mut calls = Vec::new();
        for service in self.every_service() {
            calls.extend(service.active_calls());
        }
        calls
    }

    fn participant_registration_expectation(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<ParticipantRegistrationExpectation> {
        self.service(call_id)
            .participant_registration_expectation(call_id, identity)
    }

    fn prepare_participant_registration<'a>(
        &'a self,
        call_id: &'a CallId,
        identity: &'a Identity,
    ) -> ParticipantPreparationFuture<'a> {
        let service = self.service(call_id);
        Box::pin(async move {
            service
                .prepare_participant_registration(call_id, identity)
                .await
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
        self.service(call_id).issue_join_token_with_session(
            call_id,
            identity,
            capabilities,
            session,
            occupant,
            expected,
        )
    }

    fn issue_join_token_with_session_ttl(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
        publication: SessionPublication<'_>,
        ttl_cap: Option<Duration>,
    ) -> Result<Option<JoinToken>, SfuError> {
        self.service(call_id).issue_join_token_with_session_ttl(
            call_id,
            identity,
            capabilities,
            publication,
            ttl_cap,
        )
    }

    fn rollback_participant_registration(
        &self,
        call_id: &CallId,
        identity: &Identity,
        expected: ParticipantRegistrationExpectation,
    ) -> SessionScopedTeardown {
        self.service(call_id)
            .rollback_participant_registration(call_id, identity, expected)
    }

    fn issue_turn_credentials(&self, identity: &Identity) -> Result<TurnCredential, SfuError> {
        self.account_service(identity)
            .issue_turn_credentials(identity)
    }

    fn register_call_participant(&self, call_id: &CallId, identity: &Identity) {
        self.service(call_id)
            .register_call_participant(call_id, identity);
    }

    fn register_call_participant_observed(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: &ObservedCallSids,
    ) -> SidObservationDisposition {
        self.service(call_id)
            .register_call_participant_observed(call_id, identity, observed_sids)
    }

    fn has_call_participant(&self, call_id: &CallId, identity: &Identity) -> bool {
        self.service(call_id)
            .has_call_participant(call_id, identity)
    }

    fn participant_registered_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        self.service(call_id)
            .participant_registered_at(call_id, identity)
    }

    fn participant_last_minted_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        self.service(call_id)
            .participant_last_minted_at(call_id, identity)
    }

    fn register_call_participant_with_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
        session: &SessionBinding,
        occupant: OccupancySessionGeneration,
    ) {
        self.service(call_id)
            .register_call_participant_with_session(call_id, identity, session, occupant);
    }

    fn participant_session_binding(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<SessionBinding> {
        self.service(call_id)
            .participant_session_binding(call_id, identity)
    }

    fn participant_occupant_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<OccupancySessionGeneration> {
        self.service(call_id)
            .participant_occupant_session(call_id, identity)
    }

    fn unregister_call_participant_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: Option<&SessionBinding>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        self.service(call_id)
            .unregister_call_participant_if_session_matches(
                call_id,
                identity,
                presented,
                observed_sids,
            )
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
        self.service(call_id)
            .unregister_call_participant_if_occupant_matches(
                call_id,
                identity,
                presented,
                unbound,
                sid,
                observed_sids,
            )
    }

    fn unregister_call_participant(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        self.service(call_id)
            .unregister_call_participant(call_id, identity, observed_sids)
    }

    fn revoke_issued_token(&self, call_id: &CallId, identity: &Identity, jti: &Jti) {
        self.service(call_id)
            .revoke_issued_token(call_id, identity, jti);
    }

    fn note_participant_left_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: Option<&SessionBinding>,
    ) -> SessionScopedTeardown {
        self.service(call_id)
            .note_participant_left_if_session_matches(call_id, identity, observed_sids, presented)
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
        self.service(call_id)
            .note_participant_left_if_occupant_matches(
                call_id,
                identity,
                observed_sids,
                presented,
                unbound,
                sid,
            )
    }

    fn note_participant_left(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        self.service(call_id)
            .note_participant_left(call_id, identity, observed_sids)
    }

    fn observe_call_participant_sids(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        direction: SidObservationDirection,
    ) -> SidObservationDisposition {
        self.service(call_id).observe_call_participant_sids(
            call_id,
            identity,
            observed_sids,
            direction,
        )
    }

    fn update_participant_capabilities(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) {
        self.service(call_id)
            .update_participant_capabilities(call_id, identity, capabilities);
    }

    fn is_revoked(&self, jti: &Jti) -> bool {
        // A token id carries no room; ids are random and unique to the SFU
        // that minted them, so only the minting SFU can know it.
        self.every_service()
            .iter()
            .any(|service| service.is_revoked(jti))
    }

    fn ws_url(&self) -> &WebsocketUrl {
        self.shared.service.ws_url()
    }

    fn turn_host(&self) -> &TurnHost {
        self.shared.service.turn_host()
    }

    fn webhook_secret(&self) -> &ApiSecret {
        self.shared.service.webhook_secret()
    }

    fn webhook_secret_for_room(&self, owner: Option<&CallRoomOwner>) -> ApiSecret {
        match self.dedicated.for_room(owner) {
            Some(sfu) => sfu.service.webhook_secret().clone(),
            None => self.shared.service.webhook_secret().clone(),
        }
    }

    fn turn_endpoint(&self, identity: &Identity) -> Option<TurnEndpoint> {
        self.account_service(identity).turn_endpoint(identity)
    }

    fn participants_for_call(&self, call_id: &CallId) -> Vec<Identity> {
        self.service(call_id).participants_for_call(call_id)
    }
}

impl SfuReconciler for SfuRouter {
    fn reconcile_active_calls(&self, grace: Duration) -> ReconcileFuture<'_> {
        let mut reconcilers = vec![Arc::clone(&self.shared.reconciler)];
        reconcilers.extend(
            self.dedicated
                .all()
                .into_iter()
                .map(|sfu| Arc::clone(&sfu.reconciler)),
        );
        Box::pin(async move {
            let mut total = ReconcilePassSummary::default();
            for reconciler in reconcilers {
                let pass = reconciler.reconcile_active_calls(grace).await;
                total.swept.extend(pass.swept);
                total.rooms_examined += pass.rooms_examined;
                total.rooms_adopted += pass.rooms_adopted;
                total.rooms_swept += pass.rooms_swept;
                total.occupancy_failures += pass.occupancy_failures;
            }
            total
        })
    }

    fn live_participants<'a>(&'a self, call_id: &'a CallId) -> LiveParticipantsFuture<'a> {
        let reconciler = self.reconciler(call_id);
        Box::pin(async move { reconciler.live_participants(call_id).await })
    }
}

/// The admin executors of the shared SFU and the dedicated SFUs, for the
/// durable teardown drain: an intent runs on the SFU its call lives on.
#[derive(Clone)]
pub struct CallTeardownExecutors {
    shared: LiveKitTeardownExecutor,
    dedicated: Option<Arc<dyn DedicatedSfus>>,
}

impl CallTeardownExecutors {
    /// The executor of the SFU that holds `call_id`.
    pub fn for_call(&self, call_id: &CallId) -> LiveKitTeardownExecutor {
        self.dedicated
            .as_ref()
            .and_then(|dedicated| {
                dedicated.for_room(CallRoomOwner::parse(call_id.as_str()).as_ref())
            })
            .map_or_else(|| self.shared.clone(), |sfu| sfu.teardown_executor.clone())
    }
}

impl From<LiveKitTeardownExecutor> for CallTeardownExecutors {
    /// A deployment with only the shared SFU.
    fn from(shared: LiveKitTeardownExecutor) -> Self {
        Self {
            shared,
            dedicated: None,
        }
    }
}
