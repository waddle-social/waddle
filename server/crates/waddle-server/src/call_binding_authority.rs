//! Adapter between the tenant's durable binding transactions and the SFU
//! router's process-local projection. The caller must establish admission
//! before asking for a binding, and confirm termination before ending one.
//! No provider is inferred from a participant's home or from an unverified
//! provider observation.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use jid::DomainPart;
use tokio::sync::Mutex;
use waddle_sfu::{
    BindingRouteConflict, CallId, CallRoomOwner, CallTeardownIntentLite, Identity,
    LiveKitTeardownExecutor, MediaCapabilities, RoomSid, SfuError, SfuRouter, TeardownExecution,
    TeardownTargetLite, TenantSfu, MAX_TOKEN_TTL_SECONDS, RECONCILE_GRACE_SECONDS,
};

use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore,
    ProviderDescriptor, ProviderId, ProviderOperationClaim, ProviderOperationKey, ProviderRecord,
    ProviderState,
};
use crate::call_teardown_outbox::{
    CallTeardownIntentId, CallTeardownOutboxError, CallTeardownOutboxStore,
};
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
    #[error("another provider operation owns the durable binding reservation")]
    ProviderOperationBusy,
}

/// Current authorization for a durable moderation obligation, derived only
/// after acquiring its identity-scoped reservation. It is not an old grant
/// delta: a returned occupant receives their present voice instead.
pub(crate) enum RecheckedProviderAction {
    Teardown,
    UpdateCapabilities(MediaCapabilities),
    Skip(TeardownExecution),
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
    /// Local direct-call participants captured before the exact registry is released.
    pub direct_ended_participants: Vec<(BindingId, Identity)>,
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
            if record.state == ProviderState::Retired {
                projection.providers.remove(&record.id);
                continue;
            }
            if projection.providers.contains_key(&record.id) {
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
        self.bind_authorized_for_participants(call_id, now_ms, &[])
            .await
    }

    pub async fn bind_authorized_for_participants(
        &self,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let binding =
            CallBindingStore::bind_for_participants(&mut tx, call_id, now_ms, identities).await?;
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
        self.admit_existing_for_participants(call_id, now_ms, &[])
            .await
    }

    pub async fn admit_existing_for_participants(
        &self,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let incumbent =
            CallBindingStore::admit_existing_for_participants(&mut tx, call_id, now_ms, identities)
                .await?;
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
        self.admit_exact_for_participants(call_id, id, now_ms, &[])
            .await
    }

    pub async fn admit_exact_for_participants(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        identities: &[Identity],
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
        let incumbent =
            CallBindingStore::admit_existing_for_participants(&mut tx, call_id, now_ms, identities)
                .await?;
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
        self.publish_for_participants(call_id, id, now_ms, &[], apply)
            .await
    }

    pub async fn publish_for_participants<T>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        identities: &[Identity],
        apply: impl FnOnce() -> Option<T> + Send,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let Some(binding) =
            CallBindingStore::admit_existing_for_participants(&mut tx, call_id, now_ms, identities)
                .await?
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

    /// Read an exact current binding even when its provider handle cannot
    /// load. This is evidence for retry custody, never a provider route.
    pub(crate) async fn read_active_binding(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        Ok(self.store.active_binding(call_id).await?)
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
    /// Reserve the exact binding in a short write transaction, then release
    /// both the projection and tenant writer before any provider I/O.
    pub async fn execute_teardown_for_intent(
        &self,
        intent: &CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
    ) -> Result<TeardownExecution, CallBindingAuthorityError> {
        self.execute_teardown_rechecked(
            intent,
            intent_id,
            std::future::ready(RecheckedProviderAction::Teardown),
        )
        .await
    }

    /// Current room authorization is checked with the subject's admission
    /// excluded. The derived action selects a confirmed provider removal or
    /// grant update; a skipped action leaves no false uncertainty reservation.
    pub(crate) async fn execute_teardown_rechecked(
        &self,
        intent: &CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
        authorize: impl Future<Output = RecheckedProviderAction> + Send,
    ) -> Result<TeardownExecution, CallBindingAuthorityError> {
        self.check_owner(&intent.call_id)?;
        let Some(id) = intent.binding_id else {
            return Ok(TeardownExecution::StaleGeneration);
        };
        let deadline = tokio::time::Instant::now() + DRAIN_OPERATION_TIMEOUT;
        let (executor, claim) = {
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
            let claim = CallBindingStore::claim_provider_operation(
                &mut tx,
                id,
                ProviderOperationKey::Teardown {
                    intent_id,
                    identity: match &intent.target {
                        TeardownTargetLite::Participant { identity, .. }
                        | TeardownTargetLite::DisplacedParticipant { identity, .. } => {
                            Some(identity)
                        }
                        TeardownTargetLite::Room => None,
                    },
                },
                crate::time::now_ms(),
            )
            .await?;
            tx.commit().await?;
            let Some(claim) = claim else {
                return Err(CallBindingAuthorityError::ProviderOperationBusy);
            };
            (executor, claim)
        };

        // Cancellation, timeout or a transport error cannot prove that the
        // remote request did not execute. Leave its token for a later retry;
        // a successor cannot be admitted just because the retry time passes.
        if tokio::time::Instant::now() >= deadline {
            // The future has not been polled: no provider request can
            // have escaped. Do not retain a false uncertainty fence.
            self.release_unstarted_operation(id, claim).await?;
            return Err(CallBindingAuthorityError::ProviderOperationTimeout);
        }
        let action = match tokio::time::timeout_at(deadline, authorize).await {
            Ok(RecheckedProviderAction::Skip(outcome)) => {
                self.release_unstarted_operation(id, claim).await?;
                return Ok(outcome);
            }
            Ok(action) => action,
            Err(_) => {
                self.release_unstarted_operation(id, claim).await?;
                return Err(CallBindingAuthorityError::ProviderOperationTimeout);
            }
        };
        if tokio::time::Instant::now() >= deadline {
            self.release_unstarted_operation(id, claim).await?;
            return Err(CallBindingAuthorityError::ProviderOperationTimeout);
        }
        let outcome = match tokio::time::timeout_at(deadline, async {
            match action {
                RecheckedProviderAction::Teardown => executor.execute(intent).await,
                RecheckedProviderAction::UpdateCapabilities(capabilities) => {
                    let TeardownTargetLite::Participant { identity, .. } = &intent.target else {
                        return Ok(TeardownExecution::StaleGeneration);
                    };
                    executor
                        .update_bound_participant_capabilities(
                            &intent.call_id,
                            id,
                            identity,
                            capabilities,
                        )
                        .await
                }
                RecheckedProviderAction::Skip(outcome) => Ok(outcome),
            }
        })
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Err(CallBindingAuthorityError::ProviderOperationTimeout),
        };
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let released =
            CallBindingStore::release_provider_operation(&mut tx, id, claim, None).await?;
        tx.commit().await?;
        if !released {
            return Err(CallBindingAuthorityError::ProviderOperationBusy);
        }
        Ok(outcome)
    }

    /// Release a reservation only when its provider future was never
    /// polled. A timeout after polling still requires quarantine.
    async fn release_unstarted_operation(
        &self,
        binding_id: BindingId,
        claim: ProviderOperationClaim,
    ) -> Result<(), CallBindingAuthorityError> {
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        CallBindingStore::release_provider_operation(&mut tx, binding_id, claim, None).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The outbox has determined that this exact intent is no longer
    /// eligible to execute. Keep the operation fence until the conservative
    /// settlement deadline, then explicitly discard its reservation.
    pub async fn settle_abandoned_teardown(
        &self,
        call_id: &CallId,
        id: BindingId,
        intent_id: &CallTeardownIntentId,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        if CallBindingStore::binding_in(&mut tx, id)
            .await?
            .is_some_and(|binding| binding.call_id != *call_id)
        {
            return Err(CallBindingError::InvalidRecord.into());
        }
        let settled = CallBindingStore::settle_abandoned_operation(
            &mut tx,
            id,
            intent_id,
            crate::time::now_ms(),
        )
        .await?;
        tx.commit().await?;
        Ok(settled)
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

    /// Confirm every due forced drain on its exact provider. A durable
    /// ending fence refuses new admissions, and an exclusive operation token
    /// prevents a competing replica from completing while a delete is in flight.
    /// No HTTP operation holds a tenant writer or projection mutex.
    pub async fn drain_due(
        &self,
        now_ms: i64,
    ) -> Result<DrainPassSummary, CallBindingAuthorityError> {
        self.drain_due_with_confirmed_absent(now_ms, &HashSet::new())
            .await
    }

    /// An explicit operator attestation may confirm a permanently destroyed
    /// provider for an exact binding only after the durable drain starts.
    /// The caller must establish that old provider requests cannot still execute.
    pub async fn drain_due_with_confirmed_absent(
        &self,
        now_ms: i64,
        confirmed_destroyed: &HashSet<BindingId>,
    ) -> Result<DrainPassSummary, CallBindingAuthorityError> {
        if now_ms < 0 {
            return Err(CallBindingError::InvalidTime.into());
        }
        let mut summary = DrainPassSummary::default();
        // The supplied wall-clock value makes deterministic tests possible;
        // monotonic elapsed time keeps later candidates' leases fresh even
        // after earlier provider calls consumed several seconds.
        let pass_started = tokio::time::Instant::now();
        let attempt_now = || {
            now_ms.saturating_add(
                i64::try_from(pass_started.elapsed().as_millis()).unwrap_or(i64::MAX),
            )
        };
        let candidates = {
            let projection = self.projection.lock().await;
            projection.ensure_attached()?;
            self.store.due_bindings(now_ms).await?
        };
        for candidate in candidates {
            self.check_owner(&candidate.call_id)?;
            let deadline = tokio::time::Instant::now() + DRAIN_OPERATION_TIMEOUT;
            let (binding, claim, executor, destroyed, participants) = {
                let mut projection = self.projection.lock().await;
                projection.ensure_attached()?;
                let mut tx = self.db.begin_immediate().await?;
                CallBindingStore::begin_due_drain(&mut tx, candidate.id, now_ms).await?;
                let binding = CallBindingStore::binding_in(&mut tx, candidate.id)
                    .await?
                    .ok_or(CallBindingError::InvalidRecord)?;
                if binding.end.is_some() {
                    tx.rollback().await?;
                    self.release_projection(&binding, &mut projection);
                    continue;
                }
                if binding.termination_requested_at_ms.is_none() {
                    tx.rollback().await?;
                    continue;
                }
                // Commit the irreversible drain fence independently
                // of any provider operation. Missing credentials do
                // not imply that a destructive request was issued.
                tx.commit().await?;
                self.project(&binding, &mut projection).await?;
                let executor = self
                    .router
                    .teardown_executors()
                    .for_binding(&binding.call_id, binding.id);
                let mut tx = self.db.begin_immediate().await?;
                // Another replica may have ended this incarnation
                // while we projected its route.
                let current = CallBindingStore::binding_in(&mut tx, binding.id)
                    .await?
                    .ok_or(CallBindingError::InvalidRecord)?;
                if current.end.is_some() {
                    tx.rollback().await?;
                    self.release_projection(&binding, &mut projection);
                    continue;
                }
                let destroyed = confirmed_destroyed.contains(&binding.id)
                    && CallBindingStore::provider_draining_in(&mut tx, binding.provider_id).await?;
                if (!destroyed && executor.is_none()) || tokio::time::Instant::now() >= deadline {
                    tx.rollback().await?;
                    summary.pending += 1;
                    continue;
                }
                // The exact executor (or explicit absence attestation)
                // exists. Only now reserve the potentially mutating
                // operation before releasing the writer and projection.
                let claim = CallBindingStore::claim_provider_operation(
                    &mut tx,
                    binding.id,
                    ProviderOperationKey::Drain,
                    attempt_now(),
                )
                .await?;
                tx.commit().await?;
                let Some(claim) = claim else {
                    continue;
                };
                let participants = if matches!(
                    CallRoomOwner::parse(binding.call_id.as_str()),
                    Some(CallRoomOwner::Initiator(_))
                ) {
                    self.router
                        .bound_sfu(&binding.call_id, binding.id)
                        .map(|sfu| sfu.service.participants_for_call(&binding.call_id))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (binding, claim, executor, destroyed, participants)
            };
            summary.attempted += 1;
            let outcome = if destroyed {
                Ok(Ok(TeardownExecution::Executed))
            } else if let Some(executor) = executor {
                if tokio::time::Instant::now() >= deadline {
                    self.release_unstarted_operation(binding.id, claim).await?;
                    summary.pending += 1;
                    continue;
                }
                tokio::time::timeout_at(
                    deadline,
                    executor.force_end_bound_call(&binding.call_id, binding.id),
                )
                .await
            } else {
                // No provider future was polled. Any prior operation
                // had already passed settlement before this claim.
                self.release_unstarted_operation(binding.id, claim).await?;
                summary.pending += 1;
                continue;
            };
            match outcome {
                Ok(Ok(TeardownExecution::Executed)) => {
                    let mut projection = self.projection.lock().await;
                    projection.ensure_attached()?;
                    let mut tx = self.db.begin_immediate().await?;
                    if destroyed
                        && !CallBindingStore::provider_draining_in(&mut tx, binding.provider_id)
                            .await?
                    {
                        // Attestation is no longer applicable; no RPC
                        // was sent, so release this unstarted operation.
                        CallBindingStore::release_provider_operation(
                            &mut tx, binding.id, claim, None,
                        )
                        .await?;
                        tx.commit().await?;
                        summary.pending += 1;
                        continue;
                    }
                    if !CallBindingStore::release_provider_operation(
                        &mut tx, binding.id, claim, None,
                    )
                    .await?
                    {
                        tx.rollback().await?;
                        summary.pending += 1;
                        continue;
                    }
                    if !CallBindingStore::end_drained(&mut tx, binding.id, attempt_now()).await? {
                        return Err(CallBindingError::InvalidRecord.into());
                    }
                    let terminal = CallBindingStore::binding_in(&mut tx, binding.id)
                        .await?
                        .ok_or(CallBindingError::InvalidRecord)?;
                    CallTeardownOutboxStore::append_terminal_muji_sweep(
                        &mut tx,
                        &terminal,
                        attempt_now(),
                    )
                    .await?;
                    tx.commit().await?;
                    self.release_projection(&binding, &mut projection);
                    tracing::info!(call_id = %binding.call_id, binding_id = %binding.id, reason = BindingEndReason::SfuDrained.as_str(), "confirmed forced SFU drain");
                    summary.ended += 1;
                    summary.direct_ended_participants.extend(
                        participants
                            .into_iter()
                            .map(|identity| (binding.id, identity)),
                    );
                    summary.ended_bindings.push(terminal);
                }
                Ok(Ok(_)) => {
                    // A definitive but nonterminal response is safe to
                    // retry soon; the irreversible drain fence still holds.
                    let projection = self.projection.lock().await;
                    projection.ensure_attached()?;
                    let mut tx = self.db.begin_immediate().await?;
                    CallBindingStore::release_provider_operation(
                        &mut tx,
                        binding.id,
                        claim,
                        Some(CallBindingStore::provider_retry_at(claim, attempt_now())),
                    )
                    .await?;
                    tx.commit().await?;
                    summary.pending += 1;
                }
                _ => {
                    // Keep the durable token after an uncertain result.
                    // Other replicas will not issue a retry until settlement.
                    tracing::warn!(call_id = %binding.call_id, binding_id = %binding.id, "provider termination not confirmed; forced SFU drain remains pending");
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
        let candidates = {
            let projection = self.projection.lock().await;
            projection.ensure_attached()?;
            self.store.active_bindings().await?
        };
        for candidate in candidates {
            if candidate.termination_requested_at_ms.is_some() {
                continue;
            }
            if candidate.observed_room_sid.is_none() {
                let Some(executor) = self.current_executor(&candidate).await? else {
                    continue;
                };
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
            } else if candidate.last_admitted_at_ms <= cutoff_ms {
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
        let candidates = {
            let projection = self.projection.lock().await;
            projection.ensure_attached()?;
            self.store.absence_candidates_before(cutoff_ms).await?
        };
        for candidate in candidates {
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

    /// Presence is a read-only provider probe, not an external mutation.
    /// Its result is usable only while the exact admission revision and
    /// observed SID remain unchanged; that CAS needs no lock during I/O.
    async fn end_after_provider_absence(
        &self,
        candidate: &CallBinding,
        cutoff_ms: i64,
        now_ms: i64,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        let Some(executor) = self.current_executor(candidate).await? else {
            return Ok(None);
        };
        if !matches!(
            tokio::time::timeout(
                DRAIN_OPERATION_TIMEOUT,
                executor.confirm_room_absent(&candidate.call_id, candidate.id)
            )
            .await,
            Ok(Ok(true))
        ) {
            return Ok(None);
        }
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        if CallBindingStore::binding_in(&mut tx, candidate.id)
            .await?
            .as_ref()
            != Some(candidate)
        {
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
            tx.rollback().await?;
            return Ok(None);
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

    /// Deliver a best-effort direct-call end notice only while no successor
    /// exists. Publishing must be synchronous and must never perform provider
    /// or transport I/O: the short write transaction fences new admission.
    pub async fn with_terminal_direct_notice(
        &self,
        binding: &CallBinding,
        publish: impl FnOnce(),
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        if !matches!(
            CallRoomOwner::parse(binding.call_id.as_str()),
            Some(CallRoomOwner::Initiator(_))
        ) {
            return Ok(false);
        }
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let mut tx = self.db.begin_immediate().await?;
        let exact_terminal = CallBindingStore::binding_in(&mut tx, binding.id)
            .await?
            .is_some_and(|record| record == *binding && record.end.is_some());
        if !exact_terminal
            || CallBindingStore::has_active_binding_in(&mut tx, &binding.call_id).await?
        {
            tx.rollback().await?;
            return Ok(false);
        }
        publish();
        tx.commit().await?;
        Ok(true)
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
                .is_some_and(|persisted| persisted.end.is_none())
            {
                // A pending provider operation or forced drain prevented
                // this terminal transition. Do not release its reservation.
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
