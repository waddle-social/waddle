//! Adapter between the tenant's durable binding transactions and the SFU
//! router's process-local projection. The caller must establish admission
//! before asking for a binding, and confirm termination before ending one.
//! No provider is inferred from a participant's home or from an unverified
//! provider observation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use jid::DomainPart;
use tokio::sync::Mutex;
use waddle_sfu::{
    BindingRouteConflict, CallId, CallRoomOwner, CallTeardownIntentLite, LiveKitTeardownExecutor,
    RoomSid, SfuError, SfuRouter, TeardownExecution, TenantSfu, MAX_TOKEN_TTL_SECONDS,
    RECONCILE_GRACE_SECONDS,
};

use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore,
    ProviderDescriptor, ProviderId, ProviderRecord, ProviderState,
};
use crate::call_teardown_outbox::{CallTeardownOutboxError, CallTeardownOutboxStore};
use crate::db::{Database, DatabaseError};

#[derive(Debug, thiserror::Error)]
pub enum CallBindingAuthorityError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Store(#[from] CallBindingError),
    #[error(transparent)]
    Route(#[from] BindingRouteConflict),
    #[error("call does not belong to this tenant")]
    WrongTenant,
    #[error("SFU handle does not match its provider descriptor")]
    ProviderMismatch,
    #[error("the call's bound SFU is unavailable")]
    ProviderUnavailable,
    #[error("this tenant's call binding authority has been detached")]
    Detached,
    #[error(transparent)]
    Provider(#[from] SfuError),
    #[error(transparent)]
    Outbox(#[from] CallTeardownOutboxError),
    #[error("the bound SFU operation timed out before confirmation")]
    ProviderOperationTimeout,
}

/// A bounded drain pass. Unavailable or unconfirmed provider operations are
/// pending; their durable ending fence survives until a retry can confirm.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainPassSummary {
    pub attempted: usize,
    pub ended: usize,
    pub pending: usize,
    /// Confirmed terminal binding snapshots for binding-specific actor cleanup.
    pub ended_bindings: Vec<CallBinding>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaBindingReconcileSummary {
    pub observed: usize,
    pub ended: usize,
    pub reaped: usize,
    pub ended_bindings: Vec<CallBinding>,
}

const DRAIN_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);
const UNUSED_BINDING_GRACE_MS: i64 = (MAX_TOKEN_TTL_SECONDS + RECONCILE_GRACE_SECONDS) * 1000;
const MEDIA_ABSENCE_GRACE_MS: i64 = 30_000;

/// A tenant-specific authority projection. This is deliberately independent
/// of credential loading: the startup/reload adapter supplies the exact
/// configured or retained provider handle for each persisted descriptor.
/// No secrets are stored in the binding database.
pub struct CallBindingAuthority {
    db: Database,
    store: CallBindingStore,
    router: Arc<SfuRouter>,
    account_domain: DomainPart,
    muc_domain: Option<DomainPart>,
    // A single local authority serializes projection writes with transaction
    // acceptance. The database uniqueness constraints arbitrate replicas.
    projection: Mutex<Projection>,
}

#[derive(Default)]
struct Projection {
    providers: HashMap<ProviderId, Arc<TenantSfu>>,
    // Remember the names this tenant has projected so recovery can also
    // reconcile calls absent from the current durable active-binding list.
    calls: HashMap<CallId, BindingId>,
    detached: bool,
}

impl Projection {
    fn ensure_attached(&self) -> Result<(), CallBindingAuthorityError> {
        if self.detached {
            Err(CallBindingAuthorityError::Detached)
        } else {
            Ok(())
        }
    }
}

impl CallBindingAuthority {
    pub fn new(
        db: Database,
        router: Arc<SfuRouter>,
        account_domain: DomainPart,
        muc_domain: Option<DomainPart>,
    ) -> Self {
        Self {
            store: CallBindingStore::new(db.clone()),
            db,
            router,
            account_domain,
            muc_domain,
            projection: Mutex::new(Projection::default()),
        }
    }

    /// Stop the process-local authority before tenant eviction/purge.
    /// Exact-ID release cannot remove a successor's projection if a stale
    /// authority still held an Arc. No durable binding is ended by detach.
    pub async fn detach(&self) {
        let mut projection = self.projection.lock().await;
        projection.detached = true;
        for (call_id, id) in projection.calls.drain() {
            self.router.release_binding(&call_id, id);
        }
        projection.providers.clear();
    }

    fn check_owner(&self, call_id: &CallId) -> Result<(), CallBindingAuthorityError> {
        let owned = match CallRoomOwner::parse(call_id.as_str()) {
            Some(CallRoomOwner::MucRoom(room)) => self
                .muc_domain
                .as_ref()
                .is_some_and(|domain| domain.as_str() == room.domain().as_str()),
            Some(CallRoomOwner::Initiator(account)) => {
                self.account_domain.as_str() == account.domain().as_str()
            }
            None => false,
        };
        if owned {
            Ok(())
        } else {
            Err(CallBindingAuthorityError::WrongTenant)
        }
    }

    fn check_provider(
        descriptor: &ProviderDescriptor,
        handle: &TenantSfu,
    ) -> Result<(), CallBindingAuthorityError> {
        if descriptor.endpoint() == handle.service.ws_url() {
            Ok(())
        } else {
            Err(CallBindingAuthorityError::ProviderMismatch)
        }
    }

    /// An accepted tenant configuration selects the provider for *new* calls.
    /// Existing provider handles remain retained while their calls drain.
    /// Same-provider rotation must preserve the service (and its registry).
    pub async fn select_current(
        &self,
        selected: Option<(&ProviderDescriptor, Arc<TenantSfu>)>,
        now_ms: i64,
        deadline_ms: i64,
    ) -> Result<Option<ProviderRecord>, CallBindingAuthorityError> {
        if let Some((descriptor, handle)) = &selected {
            Self::check_provider(descriptor, handle)?;
        }
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let record = CallBindingStore::select_provider(
            &mut tx,
            selected.as_ref().map(|(descriptor, _)| *descriptor),
            now_ms,
            deadline_ms,
        )
        .await?;
        if let (Some(record), Some((_, handle))) = (&record, &selected) {
            if projection
                .providers
                .get(&record.id)
                .is_some_and(|existing| !Arc::ptr_eq(&existing.service, &handle.service))
            {
                // The endpoint identity has not changed: replacing its
                // running registry would lose live bindings and revocations.
                return Err(CallBindingAuthorityError::ProviderMismatch);
            }
        }
        tx.commit().await?;
        if let (Some(record), Some((_, handle))) = (&record, selected) {
            projection.providers.insert(record.id, handle);
        }
        Ok(record)
    }

    /// Rebuild the projection from durable state. A missing historical
    /// credential is not permission to fall back to the current manifest:
    /// install an unavailable reservation for its exact incarnation.
    pub async fn recover(
        &self,
        mut load: impl FnMut(&ProviderRecord) -> Option<Arc<TenantSfu>>,
    ) -> Result<(), CallBindingAuthorityError> {
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let bindings = self.store.active_bindings().await?;
        let active_calls: HashSet<_> = bindings.iter().map(|binding| &binding.call_id).collect();
        let stale_calls: Vec<_> = projection
            .calls
            .keys()
            .filter(|call_id| !active_calls.contains(call_id))
            .cloned()
            .collect();
        for call_id in stale_calls {
            self.clear_cached(&call_id).await?;
            projection.calls.remove(&call_id);
        }
        // Reserve every incumbent first. Even a malformed/unavailable
        // retained credential cannot expose current-manifest fallback.
        for binding in &bindings {
            self.check_owner(&binding.call_id)?;
            self.project_route(binding, None, &mut projection).await?;
        }
        for record in self.store.providers().await? {
            if record.state == ProviderState::Retired
                || projection.providers.contains_key(&record.id)
            {
                continue;
            }
            if let Some(handle) = load(&record) {
                Self::check_provider(&record.descriptor, &handle)?;
                projection.providers.insert(record.id, handle);
            }
        }
        for binding in bindings {
            self.project(&binding, &mut projection).await?;
        }
        Ok(())
    }

    async fn prove_terminal(
        &self,
        call_id: &CallId,
        id: BindingId,
    ) -> Result<(), CallBindingAuthorityError> {
        if self
            .store
            .binding(id)
            .await?
            .is_some_and(|persisted| persisted.call_id == *call_id && persisted.end.is_some())
        {
            Ok(())
        } else {
            // An absent active row is not evidence that a projected
            // incarnation ended; a missing or still-active terminal lookup
            // fails closed instead of exposing a current-manifest route.
            Err(CallBindingError::InvalidRecord.into())
        }
    }

    async fn clear_cached(&self, call_id: &CallId) -> Result<(), CallBindingAuthorityError> {
        let Some(cached) = self.router.binding_id(call_id) else {
            return Ok(());
        };
        self.prove_terminal(call_id, cached).await?;
        // Exact-ID release cannot remove a concurrently installed different
        // incarnation. Refrain from accepting an unexpected concurrent route.
        self.router.release_binding(call_id, cached);
        if self.router.binding_id(call_id).is_some() {
            return Err(CallBindingError::InvalidRecord.into());
        }
        Ok(())
    }

    async fn project_route(
        &self,
        binding: &CallBinding,
        handle: Option<Arc<TenantSfu>>,
        projection: &mut Projection,
    ) -> Result<(), CallBindingAuthorityError> {
        if let Some(cached) = self
            .router
            .binding_id(&binding.call_id)
            .filter(|id| *id != binding.id)
        {
            self.prove_terminal(&binding.call_id, cached).await?;
            // Replacing a stale cached route must be atomic: releasing it
            // before installing the new incumbent would momentarily expose
            // the current-manifest fallback to synchronous router callers.
            self.router.replace_ended_binding(
                binding.call_id.clone(),
                cached,
                binding.id,
                handle,
            )?;
        } else if let Some(handle) = handle {
            self.router
                .install_binding(binding.call_id.clone(), binding.id, handle)?;
        } else {
            self.router
                .install_unavailable_binding(binding.call_id.clone(), binding.id)?;
        }
        projection.calls.insert(binding.call_id.clone(), binding.id);
        Ok(())
    }

    async fn project(
        &self,
        binding: &CallBinding,
        projection: &mut Projection,
    ) -> Result<(), CallBindingAuthorityError> {
        let handle = projection.providers.get(&binding.provider_id).cloned();
        self.project_route(binding, handle, projection).await
    }

    /// Called only after the caller's signaling authorization is complete.
    /// Commit the binding before returning a route from which a token may be
    /// minted. A missing provider rolls back a new reservation, not to a
    /// different provider.
    pub async fn bind_authorized(
        &self,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let binding = CallBindingStore::bind(&mut tx, call_id, now_ms).await?;
        if !projection.providers.contains_key(&binding.provider_id) {
            tx.rollback().await?;
            // Only an incumbent that survived rollback gets projected. A
            // failed fresh admission never reserves the call name.
            if let Some(incumbent) = self.store.active_binding(call_id).await? {
                self.project(&incumbent, &mut projection).await?;
            } else {
                self.clear_cached(call_id).await?;
                projection.calls.remove(call_id);
            }
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        tx.commit().await?;
        self.project(&binding, &mut projection).await?;
        Ok(binding)
    }

    /// Admission for a tenant policy that permits an incumbent to continue,
    /// never a fresh call. The existence and deadline decision are made in
    /// one durable transaction, rather than resolving and then binding.
    pub async fn admit_existing(
        &self,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let incumbent = CallBindingStore::admit_existing(&mut tx, call_id, now_ms).await?;
        tx.commit().await?;
        let Some(binding) = incumbent else {
            self.clear_cached(call_id).await?;
            projection.calls.remove(call_id);
            return Ok(None);
        };
        self.project(&binding, &mut projection).await?;
        if !projection.providers.contains_key(&binding.provider_id) {
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        Ok(Some(binding))
    }

    /// Admit a request that sampled a specific incumbent before asynchronous
    /// validation. A terminal/replaced incumbent never becomes a fresh call
    /// and never refreshes the admission marker of its successor.
    pub async fn admit_exact(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let Some(exact) = CallBindingStore::binding_in(&mut tx, id).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if exact.call_id != *call_id {
            return Err(CallBindingError::InvalidRecord.into());
        }
        if exact.end.is_some() {
            tx.rollback().await?;
            self.release_projection(&exact, &mut projection);
            return Ok(None);
        }
        let incumbent = CallBindingStore::admit_existing(&mut tx, call_id, now_ms).await?;
        let Some(incumbent) = incumbent.filter(|binding| binding.id == id) else {
            tx.rollback().await?;
            return Ok(None);
        };
        tx.commit().await?;
        self.project(&incumbent, &mut projection).await?;
        if !projection.providers.contains_key(&incumbent.provider_id) {
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        Ok(Some(incumbent))
    }

    /// Publish token-bearing synchronous signaling effects while this
    /// exact binding's durable admission and the caller's router permit
    /// are both current. No network I/O is allowed inside `apply`.
    /// Returning `None` or a failed commit suppresses all reply effects.
    pub async fn publish<T>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        apply: impl FnOnce() -> Option<T> + Send,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let Some(binding) = CallBindingStore::admit_existing(&mut tx, call_id, now_ms).await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        if binding.id != id
            || !projection.providers.contains_key(&binding.provider_id)
            || self.router.bound_sfu(call_id, id).is_none()
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let Some(output) = apply() else {
            tx.rollback().await?;
            return Ok(None);
        };
        tx.commit().await?;
        Ok(Some(output))
    }

    /// Resolve an incumbent from durable state before an existing action.
    /// This does not create a binding for unrecognized provider reports.
    pub async fn resolve_existing(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let Some(binding) = self.store.active_binding(call_id).await? else {
            self.clear_cached(call_id).await?;
            projection.calls.remove(call_id);
            return Ok(None);
        };
        self.project(&binding, &mut projection).await?;
        if !projection.providers.contains_key(&binding.provider_id) {
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        Ok(Some(binding))
    }

    pub async fn due_bindings(
        &self,
        now_ms: i64,
    ) -> Result<Vec<CallBinding>, CallBindingAuthorityError> {
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        Ok(self.store.due_bindings(now_ms).await?)
    }

    /// Look up the exact durable incarnation, including terminal rows for
    /// late-work proofs. Never infer a binding from a reused room name.
    pub async fn binding(
        &self,
        call_id: &CallId,
        id: BindingId,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let binding = self.store.binding(id).await?;
        if binding
            .as_ref()
            .is_some_and(|binding| binding.call_id != *call_id)
        {
            return Err(CallBindingError::InvalidRecord.into());
        }
        Ok(binding)
    }

    /// Execute only a direct provider RPC from the durable teardown outbox.
    /// Actor cleanup must not use this seam (it may need the tenant database).
    /// The original binding's write lock spans the bounded external RPC, so
    /// an end/reuse on another authority cannot overtake the side effect.
    pub async fn execute_teardown(
        &self,
        intent: &CallTeardownIntentLite,
    ) -> Result<TeardownExecution, CallBindingAuthorityError> {
        self.check_owner(&intent.call_id)?;
        let Some(id) = intent.binding_id else {
            return Ok(TeardownExecution::StaleGeneration);
        };
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let Some(binding) = self.store.binding(id).await? else {
            return Ok(TeardownExecution::StaleGeneration);
        };
        if binding.call_id != intent.call_id {
            return Err(CallBindingError::InvalidRecord.into());
        }
        if binding.end.is_some() {
            self.release_projection(&binding, &mut projection);
            return Ok(TeardownExecution::StaleGeneration);
        }
        self.project(&binding, &mut projection).await?;
        let executor = self
            .router
            .teardown_executors()
            .for_binding(&intent.call_id, id)
            .ok_or(CallBindingAuthorityError::ProviderUnavailable)?;
        let mut tx = self.db.begin_immediate().await?;
        let still_active = CallBindingStore::binding_in(&mut tx, id)
            .await?
            .is_some_and(|current| {
                current.end.is_none()
                    && current.call_id == intent.call_id
                    && current.provider_id == binding.provider_id
            });
        if !still_active {
            tx.rollback().await?;
            return Ok(TeardownExecution::StaleGeneration);
        }
        match tokio::time::timeout(DRAIN_OPERATION_TIMEOUT, executor.execute(intent)).await {
            Ok(Ok(outcome)) => {
                tx.commit().await?;
                Ok(outcome)
            }
            Ok(Err(error)) => {
                tx.rollback().await?;
                Err(error.into())
            }
            Err(_) => {
                tx.rollback().await?;
                Err(CallBindingAuthorityError::ProviderOperationTimeout)
            }
        }
    }

    /// Record an authenticated participant's exact binding/room SID proof.
    /// A provider's signature alone does not prove an unobserved room name
    /// belongs to this incarnation; caller must validate token metadata.
    pub async fn observe_room(
        &self,
        call_id: &CallId,
        id: BindingId,
        room_sid: &RoomSid,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let Some(binding) = CallBindingStore::binding_in(&mut tx, id).await? else {
            tx.rollback().await?;
            return Ok(false);
        };
        if binding.call_id != *call_id {
            return Err(CallBindingError::InvalidRecord.into());
        }
        let observed = CallBindingStore::observe_room(&mut tx, id, room_sid).await?;
        tx.commit().await?;
        Ok(observed)
    }

    /// Complete an ordinary authenticated room_finished event only when
    /// its SID is the durable proof for this exact binding. Unknown or stale
    /// SID evidence can never free the name of an active incarnation.
    pub async fn end_observed_room(
        &self,
        call_id: &CallId,
        id: BindingId,
        room_sid: &RoomSid,
        expected_admission_ms: i64,
        now_ms: i64,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let Some(binding) = CallBindingStore::binding_in(&mut tx, id).await? else {
            tx.rollback().await?;
            return Ok(false);
        };
        if binding.call_id != *call_id {
            return Err(CallBindingError::InvalidRecord.into());
        }
        if binding.observed_room_sid.as_ref() != Some(room_sid) {
            tx.rollback().await?;
            return Ok(false);
        }
        let ended = CallBindingStore::end_observed_room(
            &mut tx,
            id,
            room_sid,
            expected_admission_ms,
            now_ms,
        )
        .await?;
        if ended {
            let terminal = CallBindingStore::binding_in(&mut tx, id)
                .await?
                .ok_or(CallBindingError::InvalidRecord)?;
            CallTeardownOutboxStore::append_terminal_muji_sweep(&mut tx, &terminal, now_ms).await?;
        }
        tx.commit().await?;
        if ended || binding.end.is_some() {
            self.release_projection(&binding, &mut projection);
        }
        Ok(ended)
    }

    fn release_projection(&self, binding: &CallBinding, projection: &mut Projection) {
        self.router.release_binding(&binding.call_id, binding.id);
        if projection.calls.get(&binding.call_id) == Some(&binding.id) {
            projection.calls.remove(&binding.call_id);
        }
    }

    /// Confirm every due forced drain on its exact provider. The first
    /// transaction commits an irreversible ending fence (even if the SFU is
    /// unavailable). A second, bounded write transaction spans the name-
    /// scoped provider operation and terminal CAS: no server replica can
    /// reopen the room name while another replica is deleting it. LiveKit's
    /// delete RPC has no transactional SID CAS; an uncertain RPC result is
    /// not a successful terminal transition and is retried under the fence.
    pub async fn drain_due(
        &self,
        now_ms: i64,
    ) -> Result<DrainPassSummary, CallBindingAuthorityError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime.into());
        }
        let mut summary = DrainPassSummary::default();
        for candidate in self.store.due_bindings(now_ms).await? {
            self.check_owner(&candidate.call_id)?;
            let mut projection = self.projection.lock().await;
            projection.ensure_attached()?;
            let mut tx = self.db.begin_immediate().await?;
            CallBindingStore::begin_due_drain(&mut tx, candidate.id, now_ms).await?;
            let binding = CallBindingStore::binding_in(&mut tx, candidate.id)
                .await?
                .ok_or(CallBindingError::InvalidRecord)?;
            tx.commit().await?;
            if binding.end.is_some() {
                self.release_projection(&binding, &mut projection);
                continue;
            }
            let Some(requested_at_ms) = binding.termination_requested_at_ms else {
                // The provider was reactivated before the due transition.
                continue;
            };
            self.project(&binding, &mut projection).await?;
            let Some(executor) = self
                .router
                .teardown_executors()
                .for_binding(&binding.call_id, binding.id)
            else {
                summary.attempted += 1;
                summary.pending += 1;
                continue;
            };

            // Re-read while holding the tenant write lock: another drain
            // worker may already have confirmed this same incarnation.
            let mut tx = self.db.begin_immediate().await?;
            let current = CallBindingStore::binding_in(&mut tx, binding.id)
                .await?
                .ok_or(CallBindingError::InvalidRecord)?;
            if current.end.is_some() {
                tx.rollback().await?;
                self.release_projection(&current, &mut projection);
                continue;
            }
            if current.termination_requested_at_ms != Some(requested_at_ms) {
                return Err(CallBindingError::InvalidRecord.into());
            }
            summary.attempted += 1;
            let outcome = tokio::time::timeout(
                DRAIN_OPERATION_TIMEOUT,
                executor.force_end_bound_call(&binding.call_id, binding.id),
            )
            .await;
            match outcome {
                Ok(Ok(TeardownExecution::Executed)) => {
                    if !CallBindingStore::end_drained(
                        &mut tx,
                        binding.id,
                        now_ms.max(requested_at_ms),
                    )
                    .await?
                    {
                        return Err(CallBindingError::InvalidRecord.into());
                    }
                    let terminal = CallBindingStore::binding_in(&mut tx, binding.id)
                        .await?
                        .ok_or(CallBindingError::InvalidRecord)?;
                    CallTeardownOutboxStore::append_terminal_muji_sweep(&mut tx, &terminal, now_ms)
                        .await?;
                    tx.commit().await?;
                    self.release_projection(&binding, &mut projection);
                    tracing::info!(call_id = %binding.call_id, binding_id = %binding.id, reason = BindingEndReason::SfuDrained.as_str(), "confirmed forced SFU drain");
                    summary.ended += 1;
                    summary.ended_bindings.push(terminal);
                }
                _ => {
                    tracing::warn!(call_id = %binding.call_id, binding_id = %binding.id, "provider termination not confirmed; forced SFU drain remains pending");
                    tx.rollback().await?;
                    summary.pending += 1;
                }
            }
        }
        self.retire_drained_providers().await?;
        Ok(summary)
    }

    async fn current_executor(
        &self,
        candidate: &CallBinding,
    ) -> Result<Option<LiveKitTeardownExecutor>, CallBindingAuthorityError> {
        self.check_owner(&candidate.call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        if self.store.binding(candidate.id).await?.as_ref() != Some(candidate) {
            return Ok(None);
        }
        self.project(candidate, &mut projection).await?;
        Ok(self
            .router
            .teardown_executors()
            .for_binding(&candidate.call_id, candidate.id))
    }

    /// Recover authenticated provider room evidence lost with a webhook,
    /// and reconcile a natural end after a grace period with no fresh
    /// admission. Uncertain or unobserved provider reports never end calls.
    /// Never-used admissions are handled conservatively after token expiry.
    pub async fn reconcile_media_bindings(
        &self,
        now_ms: i64,
    ) -> Result<MediaBindingReconcileSummary, CallBindingAuthorityError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime.into());
        }
        let mut summary = MediaBindingReconcileSummary::default();
        let cutoff_ms = now_ms.saturating_sub(MEDIA_ABSENCE_GRACE_MS);
        for candidate in self.store.active_bindings().await? {
            if candidate.termination_requested_at_ms.is_some() {
                continue;
            }
            let Some(executor) = self.current_executor(&candidate).await? else {
                continue;
            };
            if candidate.observed_room_sid.is_none() {
                if let Ok(Ok(Some(sid))) = tokio::time::timeout(
                    DRAIN_OPERATION_TIMEOUT,
                    executor.observe_bound_room(&candidate.call_id, candidate.id),
                )
                .await
                {
                    if self
                        .observe_room(&candidate.call_id, candidate.id, &sid)
                        .await?
                    {
                        summary.observed += 1;
                    }
                }
            } else if candidate.last_admitted_at_ms <= cutoff_ms
                && matches!(
                    tokio::time::timeout(
                        DRAIN_OPERATION_TIMEOUT,
                        executor.confirm_room_absent(&candidate.call_id, candidate.id)
                    )
                    .await,
                    Ok(Ok(true))
                )
            {
                if let Some(terminal) = self
                    .end_after_provider_absence(&candidate, cutoff_ms, now_ms)
                    .await?
                {
                    summary.ended += 1;
                    summary.ended_bindings.push(terminal);
                }
            }
        }
        // Reap a never-used admission only after any token minted at the
        // latest admission has expired, again after exact provider absence.
        let cutoff_ms = now_ms.saturating_sub(UNUSED_BINDING_GRACE_MS);
        for candidate in self.store.absence_candidates_before(cutoff_ms).await? {
            if let Some(terminal) = self
                .end_after_provider_absence(&candidate, cutoff_ms, now_ms)
                .await?
            {
                summary.reaped += 1;
                summary.ended_bindings.push(terminal);
            }
        }
        Ok(summary)
    }

    /// The final absence confirmation and terminal CAS share one bounded
    /// tenant write transaction. A concurrent admission cannot invalidate
    /// the probe between the provider response and the durable end.
    async fn end_after_provider_absence(
        &self,
        candidate: &CallBinding,
        cutoff_ms: i64,
        now_ms: i64,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(&candidate.call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        if self.store.binding(candidate.id).await?.as_ref() != Some(candidate) {
            return Ok(None);
        }
        self.project(candidate, &mut projection).await?;
        let Some(executor) = self
            .router
            .teardown_executors()
            .for_binding(&candidate.call_id, candidate.id)
        else {
            return Ok(None);
        };
        let mut tx = self.db.begin_immediate().await?;
        if CallBindingStore::binding_in(&mut tx, candidate.id)
            .await?
            .as_ref()
            != Some(candidate)
        {
            tx.rollback().await?;
            return Ok(None);
        }
        if !matches!(
            tokio::time::timeout(
                DRAIN_OPERATION_TIMEOUT,
                executor.confirm_room_absent(&candidate.call_id, candidate.id)
            )
            .await,
            Ok(Ok(true))
        ) {
            tx.rollback().await?;
            return Ok(None);
        }
        let ended = if let Some(room_sid) = candidate.observed_room_sid.as_ref() {
            CallBindingStore::end_observed_room(
                &mut tx,
                candidate.id,
                room_sid,
                candidate.last_admitted_at_ms,
                now_ms,
            )
            .await?
        } else {
            CallBindingStore::end_unused(
                &mut tx,
                candidate.id,
                candidate.last_admitted_at_ms,
                cutoff_ms,
                now_ms,
            )
            .await?
        };
        if !ended {
            return Err(CallBindingError::InvalidRecord.into());
        }
        let terminal = CallBindingStore::binding_in(&mut tx, candidate.id)
            .await?
            .ok_or(CallBindingError::InvalidRecord)?;
        CallTeardownOutboxStore::append_terminal_muji_sweep(&mut tx, &terminal, now_ms).await?;
        tx.commit().await?;
        self.release_projection(candidate, &mut projection);
        Ok(Some(terminal))
    }

    async fn retire_drained_providers(&self) -> Result<(), CallBindingAuthorityError> {
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let providers = self.store.providers().await?;
        let mut tx = self.db.begin_immediate().await?;
        let mut retired = Vec::new();
        for provider in providers {
            if provider.state == ProviderState::Retired
                || (matches!(provider.state, ProviderState::Draining { .. })
                    && CallBindingStore::retire_provider(&mut tx, provider.id).await?)
            {
                retired.push(provider.id);
            }
        }
        tx.commit().await?;
        for id in retired {
            projection.providers.remove(&id);
        }
        Ok(())
    }

    /// Persist only a termination already confirmed by the bound provider or
    /// its fenced drain operation. An old termination cannot release a new
    /// incarnation of the same call name.
    pub async fn end_confirmed(
        &self,
        binding: &CallBinding,
        now_ms: i64,
        reason: BindingEndReason,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        // The identity is immutable in SQL, so comparing the persisted row
        // before the CAS prevents a mismatched handle from ending another
        // call. The end CAS itself still decides concurrent termination.
        if !self
            .store
            .binding(binding.id)
            .await?
            .is_some_and(|persisted| {
                persisted.call_id == binding.call_id && persisted.provider_id == binding.provider_id
            })
        {
            return Err(CallBindingError::InvalidRecord.into());
        }
        let mut tx = self.db.begin_immediate().await?;
        let ended = CallBindingStore::end(&mut tx, binding.id, now_ms, reason).await?;
        if ended {
            let terminal = CallBindingStore::binding_in(&mut tx, binding.id)
                .await?
                .ok_or(CallBindingError::InvalidRecord)?;
            CallTeardownOutboxStore::append_terminal_muji_sweep(&mut tx, &terminal, now_ms).await?;
        }
        tx.commit().await?;
        if !ended {
            if self
                .store
                .binding(binding.id)
                .await?
                .is_some_and(|persisted| {
                    persisted.end.is_none() && persisted.termination_requested_at_ms.is_some()
                })
            {
                // A room_finished event during the forced delete is not a
                // separate terminal decision. Leave the ending fence for
                // the exact drain worker's provider confirmation.
                return Ok(false);
            }
            self.prove_terminal(&binding.call_id, binding.id).await?;
        }
        // A remote authority may already have won the terminal CAS. The
        // immutable persisted terminal row proves we can still release this
        // exact stale local projection, never a newer incarnation.
        self.release_projection(binding, &mut projection);
        Ok(ended)
    }
}
