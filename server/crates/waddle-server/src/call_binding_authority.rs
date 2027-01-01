//! Adapter between the tenant's durable binding transactions and the SFU
//! router's process-local projection. The caller must establish admission
//! before asking for a binding, and confirm termination before ending one.
//! No provider is inferred from a participant's home or from an unverified
//! provider observation.

mod waiting_room;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use jid::DomainPart;
use tokio::sync::Mutex;
use waddle_sfu::{
    AdminCallSite, BindingRouteConflict, CallId, CallRoomOwner, CallTeardownIntentLite,
    CallsDenial, Identity, JtiHash, LiveKitTeardownExecutor, MediaCapabilities, ObservedCallSids,
    RevokedTokenSink, RoomSid, SfuError, SfuRouter, TeardownExecution, TeardownTargetLite,
    TenantSfu, MAX_TOKEN_TTL_SECONDS, RECONCILE_GRACE_SECONDS,
};

use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::xep::xep_waddle_call_notice::NoticeCode;

use crate::audit_trail::{
    current_trace_id, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailError,
    AuditTrailStore, AuthorizedParticipant, CallAuditEvent, CallEndReason, HostMuteTarget,
    ParticipantLeaveReason, ParticipantObservation, ParticipantSnapshot, SfuId,
};
use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore, CallWaitingRoom,
    ProviderDescriptor, ProviderId, ProviderOperationClaim, ProviderOperationKey, ProviderRecord,
    ProviderState, TerminationCause, WaitingRoomRaise,
};
use crate::call_notices::{active_notices, update_active, ActiveNotice, NoticeStateError};
use crate::call_teardown_outbox::{
    CallTeardownIntentId, CallTeardownOutboxError, CallTeardownOutboxStore,
};
use crate::call_waiting_room::knock::{self, Answer, KnockRequest};
use crate::call_waiting_room::{AccountStanding, AdmissionRequest};
use crate::db::{write_settled, Database, DatabaseError, Settle, WriteTransaction};

/// Who a token-bearing publication admits, and the most participants the
/// owning tenant allows in the room afterwards.
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenAdmissions<'a> {
    pub subjects: &'a [AuthorizedParticipant],
    pub participant_limit: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallBindingAuthorityError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Store(#[from] CallBindingError),
    #[error(transparent)]
    Audit(#[from] AuditTrailError),
    #[error(transparent)]
    Notice(#[from] NoticeStateError),
    #[error(transparent)]
    Route(#[from] BindingRouteConflict),
    #[error("call does not belong to this tenant")]
    WrongTenant,
    #[error("active notices require a room call")]
    NotARoomCall,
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
    /// A voluntary departure may retire media but must not be audited as
    /// a moderation or takeover removal.
    VoluntaryTeardown,
    /// The current authorization decision explicitly removes the
    /// participant, rather than completing a voluntary signaling leave.
    RemoveParticipant,
    UpdateCapabilities(MediaCapabilities),
    Skip(TeardownExecution),
}

/// What the transaction that releases a provider operation also records.
enum TeardownSettlement {
    Release,
    /// Settle the removal marker prepared by this operation's own evidence.
    FinishRemoval,
    /// The SFU confirmed this grant for the identity (#1585).
    MediaAccess {
        identity: Identity,
        media_access: waddle_sfu::MediaAccess,
    },
}

/// How an exact-binding admission ended its transaction.
enum ExactAdmission {
    /// No such binding, or it is no longer the call's incumbent.
    Absent,
    Ended(CallBinding),
    Admitted(CallBinding),
}

/// How a drain's reservation transaction ended.
enum Reservation {
    /// Another replica ended the incarnation while its route was projected.
    Ended,
    /// No executor (or attestation) is available, or the pass ran out of time.
    Pending,
    /// Another operation holds the reservation.
    Contended,
    Claimed(ProviderOperationClaim, bool),
}

struct ForcedEndOperation {
    binding: CallBinding,
    claim: ProviderOperationClaim,
    executor: Option<LiveKitTeardownExecutor>,
    destroyed: bool,
    signaling_participants: Vec<Identity>,
    admin_notice: Option<Vec<Identity>>,
    cause: TerminationCause,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectEndRecipients {
    pub(crate) signaling: Vec<Identity>,
    pub(crate) admin_notice: Option<Vec<Identity>>,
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
    /// Signaling peers and notice recipients for each confirmed direct call.
    pub(crate) direct_end_recipients: HashMap<BindingId, DirectEndRecipients>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaBindingReconcileSummary {
    pub observed: usize,
    pub ended: usize,
    pub reaped: usize,
    pub ended_bindings: Vec<CallBinding>,
}

const DRAIN_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);
const REMOVAL_AUDIT_ALLOWANCE: Duration = Duration::from_millis(100);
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
    revocation_sink: Option<Arc<dyn RevokedTokenSink>>,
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
            revocation_sink: None,
        }
    }

    pub(crate) fn with_revoked_token_sink(mut self, sink: Arc<dyn RevokedTokenSink>) -> Self {
        self.revocation_sink = Some(sink);
        self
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
        if descriptor.endpoint() == handle.endpoint() {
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
        // The projection lock is held across the command, so the retained
        // handles it compares against cannot change before the commit.
        let descriptor = selected
            .as_ref()
            .map(|(descriptor, _)| (*descriptor).clone());
        let retained: HashMap<ProviderId, Arc<dyn waddle_sfu::SfuService>> = projection
            .providers
            .iter()
            .map(|(id, existing)| (*id, Arc::clone(&existing.service)))
            .collect();
        let incoming = selected
            .as_ref()
            .map(|(_, handle)| Arc::clone(&handle.service));
        let record = self
            .db
            .write(move |tx| {
                let record = CallBindingStore::select_provider(
                    tx,
                    descriptor.as_ref(),
                    now_ms,
                    deadline_ms,
                )?;
                if let (Some(record), Some(incoming)) = (&record, &incoming) {
                    if retained
                        .get(&record.id)
                        .is_some_and(|existing| !Arc::ptr_eq(existing, incoming))
                    {
                        // The endpoint identity has not changed: replacing its
                        // running registry would lose live bindings and revocations.
                        return Err(CallBindingAuthorityError::ProviderMismatch);
                    }
                }
                Ok(record)
            })
            .await?;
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
        if let (Some(provider), Some(sink)) = (
            self.router.bound_sfu(&binding.call_id, binding.id),
            &self.revocation_sink,
        ) {
            provider.bind_revoked_token_sink(binding.id, Arc::clone(sink));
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

    /// Accept a fresh authenticated call start and its audit record together.
    /// Call only after signaling authorization. The binding commits before
    /// returning a token route, and re-admission to an incumbent is not a
    /// second call start. Missing provider evidence rolls back the reservation.
    /// A fresh start beyond `room_limit`, the tenant's most calls in progress,
    /// is refused with [`CallBindingError::RoomLimit`].
    pub async fn bind_authorized_with_actor(
        &self,
        call_id: &CallId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
        starter: &AuditActor,
        room_limit: Option<u32>,
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let available: HashSet<ProviderId> = projection.providers.keys().copied().collect();
        let (call, identities, starter) = (
            call_id.clone(),
            request.identities.to_vec(),
            starter.clone(),
        );
        let (gate, tenant) = (request.gate, self.account_domain.clone());
        let bound = write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let new_binding = !CallBindingStore::has_active_binding_in(tx, &call)?;
            let binding = CallBindingStore::bind_for_participants(
                tx,
                &call,
                now_ms,
                &identities,
                room_limit,
                Some((gate, &tenant)),
            )?;
            if !available.contains(&binding.provider_id) {
                return Ok(Settle::Rollback(None));
            }
            if new_binding {
                let record = AuditRecord::for_binding(
                    binding.started_at_ms,
                    &binding,
                    current_trace_id(),
                    CallAuditEvent::Started {
                        actor: starter,
                        sfu: SfuId::of(&binding),
                        result: AuditResult::Succeeded,
                    },
                )?;
                AuditTrailStore::append(tx, &record)?;
            }
            Ok(Settle::Commit(Some(binding)))
        })
        .await?;
        let Some(binding) = bound else {
            // Only an incumbent that survived rollback gets projected. A
            // failed fresh admission never reserves the call name.
            if let Some(incumbent) = self.store.active_binding(call_id).await? {
                self.project(&incumbent, &mut projection).await?;
            } else {
                self.clear_cached(call_id).await?;
                projection.calls.remove(call_id);
            }
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        };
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
        self.admit_existing_inner(call_id, now_ms, &[], None).await
    }

    pub async fn admit_existing_for_participants(
        &self,
        call_id: &CallId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.admit_existing_inner(call_id, now_ms, request.identities, Some(request.gate))
            .await
    }

    async fn admit_existing_inner(
        &self,
        call_id: &CallId,
        now_ms: i64,
        identities: &[Identity],
        gate: Option<crate::call_waiting_room::AdmissionGate>,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, identities) = (call_id.clone(), identities.to_vec());
        let tenant = self.account_domain.clone();
        let incumbent = self
            .db
            .write(move |tx| {
                CallBindingStore::admit_existing_for_participants(
                    tx,
                    &call,
                    now_ms,
                    &identities,
                    gate.map(|gate| (gate, &tenant)),
                )
            })
            .await?;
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
        self.admit_exact_inner(call_id, id, now_ms, &[], None).await
    }

    pub async fn admit_exact_for_participants(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.admit_exact_inner(call_id, id, now_ms, request.identities, Some(request.gate))
            .await
    }

    async fn admit_exact_inner(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        identities: &[Identity],
        gate: Option<crate::call_waiting_room::AdmissionGate>,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, identities) = (call_id.clone(), identities.to_vec());
        let tenant = self.account_domain.clone();
        let admitted = write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let Some(exact) = CallBindingStore::binding_in(tx, id)? else {
                return Ok(Settle::Rollback(ExactAdmission::Absent));
            };
            if exact.call_id != call {
                return Err(CallBindingError::InvalidRecord.into());
            }
            if exact.end.is_some() {
                return Ok(Settle::Rollback(ExactAdmission::Ended(exact)));
            }
            let incumbent = CallBindingStore::admit_existing_for_participants(
                tx,
                &call,
                now_ms,
                &identities,
                gate.map(|gate| (gate, &tenant)),
            )?;
            Ok(match incumbent.filter(|binding| binding.id == id) {
                Some(incumbent) => Settle::Commit(ExactAdmission::Admitted(incumbent)),
                None => Settle::Rollback(ExactAdmission::Absent),
            })
        })
        .await?;
        let incumbent = match admitted {
            ExactAdmission::Absent => return Ok(None),
            ExactAdmission::Ended(exact) => {
                self.release_projection(&exact, &mut projection);
                return Ok(None);
            }
            ExactAdmission::Admitted(incumbent) => incumbent,
        };
        self.project(&incumbent, &mut projection).await?;
        if !projection.providers.contains_key(&incumbent.provider_id) {
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        Ok(Some(incumbent))
    }

    /// Publish a non-token effect behind the exact binding fence.
    /// Token-bearing publication must use the typed-subject method.
    pub async fn publish<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        apply: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.publish_non_token_for_participants(call_id, id, now_ms, &[], apply)
            .await
    }

    /// Fence non-token effects (and synthetic integration test callbacks)
    /// without admitting new media credentials.
    pub async fn publish_non_token_for_participants<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        identities: &[Identity],
        apply: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.publish_inner(call_id, id, now_ms, identities, None, |_, _| apply())
            .await
    }

    /// Persist the typed evidence for each issued media credential with the
    /// held publication so subsequent provider observations can be attributed
    /// without relying on a connected resource or room actor.
    pub async fn publish_for_participants_with_subjects<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
        subjects: &[AuthorizedParticipant],
        apply: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.publish_within_participant_limit(
            call_id,
            id,
            now_ms,
            request,
            TokenAdmissions {
                subjects,
                participant_limit: None,
            },
            |_| apply(),
        )
        .await
    }

    /// [`Self::publish_for_participants_with_subjects`] for a room call whose
    /// owning tenant limits its participants. When the participants would
    /// not fit, nothing is admitted and `apply` is handed the denial so it
    /// can answer the request; its output is returned either way.
    ///
    /// A 1:1 call is not counted: it has two parties by construction, and an
    /// invite re-sent to another of the callee's devices leaves the first
    /// device's admission behind.
    pub async fn publish_within_participant_limit<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
        admissions: TokenAdmissions<'_>,
        apply: impl FnOnce(Result<(), CallsDenial>) -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        self.publish_with_notices(
            call_id,
            id,
            now_ms,
            request,
            admissions,
            move |result, _| apply(result),
        )
        .await
    }

    /// Read active room consent state in the same writer transaction as token
    /// admission, before running the synchronous mint continuation.
    pub(crate) async fn publish_with_notices<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        request: AdmissionRequest<'_>,
        mut admissions: TokenAdmissions<'_>,
        apply: impl FnOnce(Result<(), CallsDenial>, Vec<ActiveNotice>) -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        let subjects = admissions.subjects;
        let fenced: HashSet<_> = request.identities.iter().collect();
        let attributed: HashSet<_> = subjects.iter().map(|subject| &subject.identity).collect();
        if fenced != attributed || attributed.len() != subjects.len() {
            return Err(AuditTrailError::InvalidRecord.into());
        }
        if !matches!(
            CallRoomOwner::parse(call_id.as_str()),
            Some(CallRoomOwner::MucRoom(_))
        ) {
            admissions.participant_limit = None;
        }
        self.publish_inner(
            call_id,
            id,
            now_ms,
            request.identities,
            Some((request.gate, admissions)),
            apply,
        )
        .await
    }

    /// Admit the participants and run `apply` as one writer command: the
    /// admission commits only if `apply` published, and `None` rolls it back.
    /// `apply` runs on the tenant's writer thread, so it must only touch
    /// in-memory state: never await, perform I/O, or wait on a lock whose
    /// holder can wait for the writer.
    async fn publish_inner<T: Send + 'static>(
        &self,
        call_id: &CallId,
        id: BindingId,
        now_ms: i64,
        identities: &[Identity],
        admissions: Option<(crate::call_waiting_room::AdmissionGate, TokenAdmissions<'_>)>,
        apply: impl FnOnce(Result<(), CallsDenial>, Vec<ActiveNotice>) -> Option<T> + Send + 'static,
    ) -> Result<Option<T>, CallBindingAuthorityError> {
        let gate = admissions.map(|(gate, _)| gate);
        let TokenAdmissions {
            subjects,
            participant_limit,
        } = admissions
            .map(|(_, admissions)| admissions)
            .unwrap_or_default();
        let tenant = self.account_domain.clone();
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        // The projection stays locked until the command settles, so this
        // snapshot is the projection the checks below used before.
        let providers: HashSet<ProviderId> = projection.providers.keys().copied().collect();
        let router = Arc::clone(&self.router);
        let (call, identities, subjects) =
            (call_id.clone(), identities.to_vec(), subjects.to_vec());
        let trace = current_trace_id();
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let Some(binding) = CallBindingStore::admit_existing_for_participants(
                tx,
                &call,
                now_ms,
                &identities,
                None,
            )?
            else {
                return Ok(Settle::Rollback(None));
            };
            let Some(provider) = router.bound_sfu(&call, id) else {
                return Ok(Settle::Rollback(None));
            };
            if binding.id != id || !providers.contains(&binding.provider_id) {
                return Ok(Settle::Rollback(None));
            }
            if let Some(gate) = gate {
                gate.check(tx, &binding, &tenant, &identities, true)?;
            }
            // The seats are counted in the command that takes them, so
            // joins racing on any replica cannot both take the last one.
            if let Some(limit) = participant_limit {
                let seats = AuditTrailStore::seats_taken(tx, &binding, &identities)?
                    .saturating_add(identities.len());
                if seats > limit as usize {
                    return Ok(Settle::Rollback(apply(
                        Err(CallsDenial::ParticipantLimit { limit }),
                        Vec::new(),
                    )));
                }
            }
            // Validate and persist admission evidence before mutating the
            // synchronous registry. If publication is refused, the command
            // rolls back both admission and binding revision.
            for subject in &subjects {
                AuditTrailStore::admit_participant(tx, &binding, subject)?;
            }
            let notices = if !subjects.is_empty()
                && matches!(
                    CallRoomOwner::parse(call.as_str()),
                    Some(CallRoomOwner::MucRoom(_))
                ) {
                active_notices(tx, binding.id)?
            } else {
                Vec::new()
            };
            let prior: Vec<_> = subjects
                .iter()
                .filter_map(|subject| {
                    let occupant = subject.generation?;
                    let registration =
                        provider.session_registration(&call, &subject.identity, occupant);
                    Some((subject, occupant, registration))
                })
                .collect();
            let Some(output) = apply(Ok(()), notices) else {
                return Ok(Settle::Rollback(None));
            };
            // An error stanza is also an output. Only a new registration
            // supersedes a voluntary hangup. A removal that already acquired
            // provider custody would have blocked this admission above.
            for (participant, occupant, previous) in prior {
                let identity = &participant.identity;
                let current = provider.session_registration(&call, identity, occupant);
                if let Some(refreshed) = current.filter(|next| previous.as_ref() != Some(next)) {
                    if let Some(gate) = gate {
                        gate.remember(tx, &binding, participant, now_ms, trace)?;
                    }
                    CallTeardownOutboxStore::retire_refreshed_hangups(
                        tx,
                        &binding,
                        identity,
                        occupant,
                        &refreshed.session,
                    )?;
                }
            }
            Ok(Settle::Commit(Some(output)))
        })
        .await
    }

    pub(crate) async fn update_active_notice(
        &self,
        call_id: &CallId,
        binding: BindingId,
        code: NoticeCode,
        notice: Option<ActiveNotice>,
    ) -> Result<(), CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        if !matches!(
            CallRoomOwner::parse(call_id.as_str()),
            Some(CallRoomOwner::MucRoom(_))
        ) {
            return Err(CallBindingAuthorityError::NotARoomCall);
        }
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let call = call_id.clone();
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            update_active(tx, &call, binding, &code, notice.as_ref())?;
            Ok(Settle::Commit(()))
        })
        .await
    }

    /// Serialize the lock, reconnect eligibility and moderator's audit
    /// event with token publication on the owning tenant's writer.
    pub(crate) async fn record_host_lock(
        &self,
        binding: &CallBinding,
        actor: AuditActor,
        locked: bool,
        present: Vec<Identity>,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        if !matches!(
            CallRoomOwner::parse(binding.call_id.as_str()),
            Some(CallRoomOwner::MucRoom(_))
        ) {
            return Err(CallBindingAuthorityError::NotARoomCall);
        }
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let expected = binding.clone();
        let trace = current_trace_id();
        self.db
            .write(move |tx| {
                let Some(current) = Self::host_binding(tx, &expected)? else {
                    return Ok(false);
                };
                let now = crate::time::now_ms();
                if !CallBindingStore::change_lock(tx, &current, locked, now, &present)? {
                    return Ok(false);
                }
                let sfu = SfuId::of(&current);
                let event = if locked {
                    CallAuditEvent::HostLock { actor, sfu }
                } else {
                    CallAuditEvent::HostUnlock { actor, sfu }
                };
                AuditTrailStore::append(
                    tx,
                    &AuditRecord::for_binding(now, &current, trace, event)?,
                )?;
                Ok(true)
            })
            .await
    }

    pub(crate) async fn answer_knock(
        &self,
        call: CallId,
        request: KnockRequest,
    ) -> Result<Answer, CallBindingAuthorityError> {
        self.check_owner(&call)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let tenant = self.account_domain.clone();
        let trace = current_trace_id();
        self.db
            .write(move |tx| {
                Ok(knock::decide(
                    tx,
                    &call,
                    &tenant,
                    request,
                    crate::time::now_ms(),
                    trace,
                )?)
            })
            .await
    }

    /// The waiting-room level in force for a call of this tenant.
    pub(crate) async fn waiting_room(
        &self,
        binding: &CallBinding,
    ) -> Result<CallWaitingRoom, CallBindingAuthorityError> {
        Ok(self
            .store
            .read_waiting_room(binding, &self.account_domain)
            .await?)
    }

    /// Raise the waiting-room level of a live call for as long as it lasts.
    /// The decision reads the level in force on the tenant's writer, so
    /// neither another moderator's raise nor the owner's setting is undone.
    pub async fn raise_waiting_room(
        &self,
        binding: &CallBinding,
        actor: AuditActor,
        level: WaitingRoomLevel,
    ) -> Result<WaitingRoomRaise, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let expected = binding.clone();
        let tenant = self.account_domain.clone();
        let trace = current_trace_id();
        self.db
            .write(move |tx| {
                let Some(current) = Self::host_binding(tx, &expected)? else {
                    return Ok(WaitingRoomRaise::CallEnded);
                };
                let from = match CallBindingStore::waiting_room(tx, &current, &tenant)? {
                    CallWaitingRoom::Level(from) => from,
                    CallWaitingRoom::RoomNotOnRecord => {
                        return Ok(WaitingRoomRaise::RoomNotOnRecord)
                    }
                    CallWaitingRoom::NotARoomCall => {
                        return Err(CallBindingAuthorityError::NotARoomCall)
                    }
                };
                match level.cmp(&from) {
                    std::cmp::Ordering::Less => return Ok(WaitingRoomRaise::Below),
                    std::cmp::Ordering::Equal => return Ok(WaitingRoomRaise::AlreadyThere),
                    std::cmp::Ordering::Greater => {}
                }
                if !CallBindingStore::store_waiting_room_raise(tx, current.id, level)? {
                    return Err(CallBindingError::InvalidRecord.into());
                }
                AuditTrailStore::append(
                    tx,
                    &AuditRecord::for_binding(
                        crate::time::now_ms(),
                        &current,
                        trace,
                        CallAuditEvent::HostRaiseWaitingRoom {
                            actor,
                            sfu: SfuId::of(&current),
                            from,
                            to: level,
                        },
                    )?,
                )?;
                Ok(WaitingRoomRaise::Raised)
            })
            .await
    }

    /// A room moderator may join the room's locked call. The entry is
    /// durable so that publication and the SFU's join report agree.
    pub(crate) async fn admit_moderator(
        &self,
        call_id: &CallId,
        moderator: &Identity,
    ) -> Result<(), CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, moderator) = (call_id.clone(), moderator.clone());
        self.db
            .write(move |tx| Ok(CallBindingStore::admit_moderator(tx, &call, &moderator)?))
            .await
    }

    fn host_binding(
        tx: &mut WriteTransaction<'_, '_>,
        expected: &CallBinding,
    ) -> Result<Option<CallBinding>, CallBindingError> {
        Ok(
            CallBindingStore::binding_in(tx, expected.id)?.filter(|current| {
                current.call_id == expected.call_id
                    && current.provider_id == expected.provider_id
                    && current.end.is_none()
                    && current.termination_requested_at_ms.is_none()
            }),
        )
    }

    /// Record a person-level decision and enqueue every observed device
    /// in the same commit. A new SID racing this command is caught by the
    /// webhook or the periodic occupancy pass under the same binding fence.
    pub(crate) async fn record_host_removal(
        &self,
        binding: &CallBinding,
        actor: AuditActor,
        room_sid: RoomSid,
        targets: Vec<waddle_sfu::LiveParticipant>,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let expected = binding.clone();
        let trace = current_trace_id();
        self.db.write(move |tx| {
            let Some(current) = Self::host_binding(tx, &expected)? else {
                return Ok(false);
            };
            let Some(first) = targets.first() else {
                return Ok(false);
            };
            let account = first.identity.as_jid().to_bare();
            if targets.iter().any(|target| target.binding_id != Some(current.id)
                || target.identity.as_jid().to_bare() != account
                || target.participant_sid.is_none()) {
                return Err(CallBindingError::InvalidRecord.into());
            }
            let Some(subject) = AuditTrailStore::admitted_subject(tx, &current, &first.identity)? else {
                return Ok(false);
            };
            if CallBindingStore::removed(tx, current.id, &first.identity)? {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO call_admission (binding_id, account, decision) VALUES (?, ?, 'removed') \
                 ON CONFLICT(binding_id, account) DO UPDATE SET decision='removed'",
                crate::db_params![current.id.to_string(), account.as_str()],
            )?;
            let now = crate::time::now_ms();
            let record = AuditRecord::for_binding(now, &current, trace, CallAuditEvent::HostRemove {
                actor, sfu: SfuId::of(&current), subject,
            })?;
            AuditTrailStore::append(tx, &record)?;
            for target in targets {
                let sid = target.participant_sid.ok_or(CallBindingError::InvalidRecord)?;
                CallTeardownOutboxStore::append_observed_revocation(
                    tx, &current, &target.identity, &room_sid, &sid, now,
                )?;
            }
            Ok(true)
        }).await
    }

    /// Record the host's intent while the exact binding is still active.
    pub(crate) async fn record_host_mute_all(
        &self,
        binding: &CallBinding,
        actor: AuditActor,
        targets: Vec<HostMuteTarget>,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let expected = binding.clone();
        let trace = current_trace_id();
        self.db
            .write(move |tx| {
                let Some(current) = Self::host_binding(tx, &expected)? else {
                    return Ok(false);
                };
                let record = AuditRecord::for_binding(
                    crate::time::now_ms(),
                    &current,
                    trace,
                    CallAuditEvent::HostMuteAll {
                        actor,
                        sfu: SfuId::of(&current),
                        targets,
                    },
                )?;
                AuditTrailStore::append(tx, &record)?;
                Ok(true)
            })
            .await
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
        let action = if matches!(
            &intent.target,
            TeardownTargetLite::RemovedParticipant { .. }
        ) {
            RecheckedProviderAction::RemoveParticipant
        } else {
            RecheckedProviderAction::Teardown
        };
        self.execute_teardown_rechecked(intent, intent_id, std::future::ready(action))
            .await
    }

    /// Execute an explicitly authorized removal under its durable intent,
    /// rather than infer removal from the provider teardown target shape.
    pub async fn execute_removal_for_intent(
        &self,
        intent: &CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
    ) -> Result<TeardownExecution, CallBindingAuthorityError> {
        self.execute_teardown_rechecked(
            intent,
            intent_id,
            std::future::ready(RecheckedProviderAction::RemoveParticipant),
        )
        .await
    }

    /// Confirm an already derived grant under its durable intent, as the
    /// authorization recheck does once it has read the occupant's voice.
    #[cfg(feature = "test-support")]
    pub async fn execute_grant_for_intent(
        &self,
        intent: &CallTeardownIntentLite,
        intent_id: &CallTeardownIntentId,
        capabilities: MediaCapabilities,
    ) -> Result<TeardownExecution, CallBindingAuthorityError> {
        self.execute_teardown_rechecked(
            intent,
            intent_id,
            std::future::ready(RecheckedProviderAction::UpdateCapabilities(capabilities)),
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
            let (intent_id, participant) = (
                intent_id.clone(),
                match &intent.target {
                    TeardownTargetLite::Participant { identity, .. }
                    | TeardownTargetLite::RemovedParticipant { identity, .. }
                    | TeardownTargetLite::DisplacedParticipant { identity, .. } => {
                        Some(identity.clone())
                    }
                    TeardownTargetLite::Room => None,
                },
            );
            let claim = write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                let claim = CallBindingStore::claim_provider_operation(
                    tx,
                    id,
                    ProviderOperationKey::Teardown {
                        intent_id: &intent_id,
                        identity: participant.as_ref(),
                    },
                    crate::time::now_ms(),
                )?;
                Ok::<_, CallBindingAuthorityError>(match claim {
                    Some(claim) => Settle::Commit(Some(claim)),
                    None => Settle::Rollback(None),
                })
            })
            .await?;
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
            self.release_skipped_teardown(id, claim, intent_id).await?;
            return Err(CallBindingAuthorityError::ProviderOperationTimeout);
        }
        let action = match tokio::time::timeout_at(deadline, authorize).await {
            Ok(RecheckedProviderAction::Skip(outcome)) => {
                self.release_skipped_teardown(id, claim, intent_id).await?;
                return Ok(outcome);
            }
            Ok(action) => action,
            Err(_) => {
                self.release_skipped_teardown(id, claim, intent_id).await?;
                return Err(CallBindingAuthorityError::ProviderOperationTimeout);
            }
        };
        if tokio::time::Instant::now() >= deadline {
            self.release_skipped_teardown(id, claim, intent_id).await?;
            return Err(CallBindingAuthorityError::ProviderOperationTimeout);
        }
        // The executor's existing bound occupancy check is sufficient
        // for operational enforcement. Reuse it for optional audit evidence
        // rather than introducing an additional provider precondition.
        let removal = matches!(&action, RecheckedProviderAction::RemoveParticipant);
        let granted = match (&action, &intent.target) {
            (
                RecheckedProviderAction::UpdateCapabilities(capabilities),
                TeardownTargetLite::Participant { identity, .. }
                | TeardownTargetLite::RemovedParticipant { identity, .. },
            ) => Some((identity.clone(), capabilities.media_access())),
            _ => None,
        };
        let observer_ran = AtomicBool::new(false);
        let marker_prepared = AtomicBool::new(false);
        // Preserve the original ten-second provider budget; an explicit
        // removal gets only this small additional bookkeeping allowance.
        let execution_deadline = if removal {
            deadline + REMOVAL_AUDIT_ALLOWANCE
        } else {
            deadline
        };
        let outcome = match tokio::time::timeout_at(execution_deadline, async {
            match action {
                RecheckedProviderAction::Teardown | RecheckedProviderAction::VoluntaryTeardown => {
                    executor.execute(intent).await
                }
                RecheckedProviderAction::RemoveParticipant => {
                    let identity = match &intent.target {
                        TeardownTargetLite::Participant { identity, .. }
                        | TeardownTargetLite::RemovedParticipant { identity, .. }
                        | TeardownTargetLite::DisplacedParticipant { identity, .. } => identity,
                        TeardownTargetLite::Room => return Ok(TeardownExecution::StaleGeneration),
                    };
                    let ran = &observer_ran;
                    let marked = &marker_prepared;
                    executor.execute_with_removal_observer(intent, |evidence| async move {
                        ran.store(true, Ordering::Relaxed);
                        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                        // Reserve nearly all remaining budget for the
                        // authorized provider RPC. Audit writer latency,
                        // ambiguity or failure cannot suppress it.
                        let budget = REMOVAL_AUDIT_ALLOWANCE.min(remaining / 10);
                        if budget.is_zero() {
                            return;
                        }
                        match tokio::time::timeout(
                            budget, self.prepare_observed_removal(id, claim, intent_id, identity, &evidence),
                        ).await {
                            Ok(Ok(prepared)) => marked.store(prepared, Ordering::Relaxed),
                            Ok(Err(error)) => tracing::warn!(call_id=%intent.call_id, %error,
                                "optional removal observation unavailable; proceeding with authorized provider operation"),
                            Err(_) => tracing::warn!(call_id=%intent.call_id,
                                "optional removal observation timed out; proceeding with authorized provider operation"),
                        }
                    }).await
                }
                RecheckedProviderAction::UpdateCapabilities(capabilities) => {
                    let identity = match &intent.target {
                        TeardownTargetLite::Participant { identity, .. }
                        | TeardownTargetLite::RemovedParticipant { identity, .. } => identity,
                        _ => return Ok(TeardownExecution::StaleGeneration),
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
        // A successful no-op without the observer proves absence; a
        // live operation may finish only the marker prepared by its own
        // guarded evidence. Exact custody release itself is not optional.
        let finish_marker = removal
            && outcome == TeardownExecution::Executed
            && (!observer_ran.load(Ordering::Relaxed) || marker_prepared.load(Ordering::Relaxed));
        let settlement = match granted {
            // The SFU holds the grant, or the participant is not connected
            // and will join with it: either way it is what the trail says.
            Some((identity, media_access)) if outcome == TeardownExecution::Executed => {
                TeardownSettlement::MediaAccess {
                    identity,
                    media_access,
                }
            }
            _ if finish_marker => TeardownSettlement::FinishRemoval,
            _ => TeardownSettlement::Release,
        };
        if !self
            .settle_teardown_operation(id, claim, intent_id, settlement)
            .await?
        {
            return Err(CallBindingAuthorityError::ProviderOperationBusy);
        }
        Ok(outcome)
    }

    /// Optional observation from the executor's already-required bound
    /// occupancy. The exact claim and eligible typed queue job remain the
    /// authority for any marker; no additional provider query is made.
    async fn prepare_observed_removal(
        &self,
        id: BindingId,
        claim: ProviderOperationClaim,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        evidence: &ObservedCallSids,
    ) -> Result<bool, CallBindingAuthorityError> {
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (intent_id, identity, evidence) =
            (intent_id.clone(), identity.clone(), evidence.clone());
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            if !CallBindingStore::owns_provider_operation(tx, id, claim)? {
                return Err(CallBindingAuthorityError::ProviderOperationBusy);
            }
            let binding =
                CallBindingStore::binding_in(tx, id)?.ok_or(CallBindingError::InvalidRecord)?;
            AuditTrailStore::clear_unowned_participant_removals(tx, id)?;
            let prepared = AuditTrailStore::prepare_observed_participant_removal(
                tx,
                &binding,
                &intent_id,
                &identity,
                &evidence,
                crate::time::now_ms(),
            )?;
            Ok(if prepared {
                Settle::Commit(true)
            } else {
                Settle::Rollback(false)
            })
        })
        .await
    }

    /// Release a definitive or known-unstarted operation's exact custody.
    /// The successful audit settlement and release are normally atomic.
    /// If optional audit bookkeeping fails, roll it back and release the
    /// proven provider token separately; its marker becomes ineligible and
    /// bounded maintenance cleans it without blocking enforcement.
    async fn settle_teardown_operation(
        &self,
        binding_id: BindingId,
        claim: ProviderOperationClaim,
        intent_id: &CallTeardownIntentId,
        settlement: TeardownSettlement,
    ) -> Result<bool, CallBindingAuthorityError> {
        let records_media_access = matches!(settlement, TeardownSettlement::MediaAccess { .. });
        let settled: Result<bool, CallBindingAuthorityError> = async {
            let projection = self.projection.lock().await;
            projection.ensure_attached()?;
            let intent_id = intent_id.clone();
            write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                if !CallBindingStore::owns_provider_operation(tx, binding_id, claim)? {
                    return Ok(Settle::Rollback(false));
                }
                match &settlement {
                    TeardownSettlement::Release => {}
                    TeardownSettlement::FinishRemoval => {
                        let binding = CallBindingStore::binding_in(tx, binding_id)?
                            .ok_or(CallBindingError::InvalidRecord)?;
                        AuditTrailStore::finish_participant_removal(
                            tx,
                            &binding,
                            &intent_id,
                            crate::time::now_ms(),
                            AuditActor::Service(AuditService::SignalingCleanup),
                        )?;
                    }
                    TeardownSettlement::MediaAccess {
                        identity,
                        media_access,
                    } => {
                        let binding = CallBindingStore::binding_in(tx, binding_id)?
                            .ok_or(CallBindingError::InvalidRecord)?;
                        AuditTrailStore::record_media_access(
                            tx,
                            &binding,
                            identity,
                            *media_access,
                            crate::time::now_ms(),
                        )?;
                    }
                }
                if !CallBindingStore::release_provider_operation(tx, binding_id, claim, None)? {
                    return Ok(Settle::Rollback(false));
                }
                AuditTrailStore::clear_participant_removal(tx, binding_id, &intent_id)?;
                Ok(Settle::Commit(true))
            })
            .await
        }
        .await;
        match settled {
            Ok(released) => Ok(released),
            Err(error) => {
                tracing::warn!(%binding_id, %error,
                    "audit settlement failed; releasing definitive provider custody");
                let projection = self.projection.lock().await;
                projection.ensure_attached()?;
                let released = self
                    .db
                    .write(move |tx| {
                        CallBindingStore::release_provider_operation(tx, binding_id, claim, None)
                    })
                    .await?;
                // A removal marker is optional evidence. The stored media
                // access is not: every later join record reads it, so the
                // obligation stays queued and the idempotent grant is
                // confirmed again.
                if records_media_access {
                    return Err(error);
                }
                Ok(released)
            }
        }
    }

    /// On an explicitly skipped or unstarted teardown, release the same
    /// exact custody without attributing a provider removal.
    async fn release_skipped_teardown(
        &self,
        binding_id: BindingId,
        claim: ProviderOperationClaim,
        intent_id: &CallTeardownIntentId,
    ) -> Result<(), CallBindingAuthorityError> {
        self.settle_teardown_operation(binding_id, claim, intent_id, TeardownSettlement::Release)
            .await?;
        Ok(())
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
        self.db
            .write(move |tx| {
                CallBindingStore::release_provider_operation(tx, binding_id, claim, None)
            })
            .await?;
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
        let (call, intent_id) = (call_id.clone(), intent_id.clone());
        self.db
            .write(move |tx| {
                if CallBindingStore::binding_in(tx, id)?
                    .is_some_and(|binding| binding.call_id != call)
                {
                    return Err(CallBindingError::InvalidRecord.into());
                }
                let settled = CallBindingStore::settle_abandoned_operation(
                    tx,
                    id,
                    &intent_id,
                    crate::time::now_ms(),
                )?;
                if settled {
                    AuditTrailStore::clear_participant_removal(tx, id, &intent_id)?;
                }
                Ok(settled)
            })
            .await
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
        let (call, room_sid) = (call_id.clone(), room_sid.clone());
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let Some(binding) = CallBindingStore::binding_in(tx, id)? else {
                return Ok(Settle::Rollback(false));
            };
            if binding.call_id != call {
                return Err(CallBindingError::InvalidRecord.into());
            }
            Ok(Settle::Commit(CallBindingStore::observe_room(
                tx, id, &room_sid,
            )?))
        })
        .await
    }

    /// Accept authenticated media join evidence in the owner database. The
    /// same transaction records room SID proof and the participant transition.
    /// Legacy observations may prove a room but cannot manufacture an audit
    /// participant admission or binding credential.
    pub async fn observe_join_without_credential(
        &self,
        call_id: &CallId,
        id: BindingId,
        identity: &Identity,
        evidence: &ObservedCallSids,
        now_ms: i64,
    ) -> Result<ParticipantObservation, CallBindingAuthorityError> {
        self.observe_join_with_credential(call_id, id, identity, evidence, None, now_ms)
            .await
    }

    pub(crate) async fn observe_join_with_credential(
        &self,
        call_id: &CallId,
        id: BindingId,
        identity: &Identity,
        evidence: &ObservedCallSids,
        jti_hash: Option<&JtiHash>,
        now_ms: i64,
    ) -> Result<ParticipantObservation, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, identity, evidence) = (call_id.clone(), identity.clone(), evidence.clone());
        let jti_hash = jti_hash.cloned();
        let provider = self.router.bound_sfu(&call, id);
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let Some(binding) = CallBindingStore::binding_in(tx, id)? else {
                return Ok(Settle::Rollback(ParticipantObservation::Stale));
            };
            if binding.call_id != call {
                return Err(CallBindingError::InvalidRecord.into());
            }
            if binding.end.is_some() || binding.termination_requested_at_ms.is_some() {
                return Ok(Settle::Rollback(ParticipantObservation::Stale));
            }
            let different_binding = evidence.binding_id.is_some_and(|reported| reported != id);
            if let Some(room_sid) = evidence.room_sid.as_ref().filter(|_| !different_binding) {
                // Preserve the first proof: room rotation for an exact current
                // binding does not replace the SID used by terminal CAS.
                CallBindingStore::observe_room(tx, id, room_sid)?;
            }
            // Check local revocations first. A write can still be in flight
            // when this verified observation reaches the tenant writer.
            let known_revoked = if different_binding {
                evidence.room_sid.is_some() && evidence.room_sid == binding.observed_room_sid
            } else {
                jti_hash.as_ref().is_some_and(|hash| {
                    provider.as_ref().is_some_and(|provider| {
                        provider.has_pending_revoked_hash(&call, id, &identity, hash)
                    })
                })
            };
            crate::call_revoked_tokens::enqueue_observed(
                tx,
                &binding,
                &identity,
                &evidence,
                jti_hash.as_ref(),
                known_revoked,
                now_ms,
            )?;
            let observation = if evidence.binding_id == Some(id)
                && evidence.room_sid.is_some()
                && evidence.participant_sid.is_some()
            {
                AuditTrailStore::observe_participant_join(
                    tx,
                    &binding,
                    &identity,
                    &evidence,
                    now_ms,
                    AuditActor::Service(AuditService::SfuWebhook),
                )?
            } else if !different_binding {
                ParticipantObservation::MissingAdmission
            } else {
                ParticipantObservation::Stale
            };
            Ok(Settle::Commit(observation))
        })
        .await
    }

    pub(crate) async fn eject_waiting_participant(
        &self,
        binding: &CallBinding,
        identity: &Identity,
        evidence: &ObservedCallSids,
        standing: AccountStanding,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let id = binding.id;
        let (identity, evidence, tenant) = (
            identity.clone(),
            evidence.clone(),
            self.account_domain.clone(),
        );
        self.db
            .write(move |tx| {
                let Some(binding) = CallBindingStore::binding_in(tx, id)? else {
                    return Ok(false);
                };
                Ok(crate::call_revoked_tokens::enqueue_waiting_room_ejection(
                    tx,
                    &binding,
                    &tenant,
                    &identity,
                    &evidence,
                    standing,
                    crate::time::now_ms(),
                )?)
            })
            .await
    }

    /// Accept a departure only for this binding and its exact admitted
    /// participant observation. A stale SID cannot close its successor.
    pub async fn observe_participant_left(
        &self,
        call_id: &CallId,
        id: BindingId,
        identity: &Identity,
        evidence: &ObservedCallSids,
        now_ms: i64,
        reason: ParticipantLeaveReason,
    ) -> Result<ParticipantObservation, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, identity, evidence) = (call_id.clone(), identity.clone(), evidence.clone());
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let Some(binding) = CallBindingStore::binding_in(tx, id)? else {
                return Ok(Settle::Rollback(ParticipantObservation::Stale));
            };
            if binding.call_id != call {
                return Err(CallBindingError::InvalidRecord.into());
            }
            if binding.end.is_some() {
                return Ok(Settle::Rollback(ParticipantObservation::Stale));
            }
            let reason = if binding.termination_requested_at_ms.is_some() {
                ParticipantLeaveReason::Removed
            } else {
                reason
            };
            let observation = if evidence.binding_id == Some(id)
                && evidence.room_sid.is_some()
                && evidence.participant_sid.is_some()
            {
                AuditTrailStore::observe_participant_leave(
                    tx,
                    &binding,
                    &identity,
                    &evidence,
                    now_ms,
                    AuditActor::Service(AuditService::SfuWebhook),
                    reason,
                )?
            } else if evidence.binding_id.is_none_or(|reported| reported == id) {
                ParticipantObservation::MissingAdmission
            } else {
                return Ok(Settle::Rollback(ParticipantObservation::Stale));
            };
            if matches!(
                observation,
                ParticipantObservation::Applied
                    | ParticipantObservation::Duplicate
                    | ParticipantObservation::HistoricalDeparture
            ) && binding.observed_room_sid.is_none()
                && binding.termination_requested_at_ms.is_none()
            {
                // A connected departure with a lost join also proves provider
                // presence. Its binding must not later be reaped as unused.
                let room_sid = evidence
                    .room_sid
                    .as_ref()
                    .ok_or(CallBindingError::InvalidRecord)?;
                if !CallBindingStore::observe_room(tx, id, room_sid)? {
                    return Err(CallBindingError::InvalidRecord.into());
                }
            }
            Ok(Settle::Commit(observation))
        })
        .await
    }

    /// Recheck whether a SID-scoped provider departure may still update
    /// signaling projection, including after a durable owner-side retry.
    pub(crate) async fn departure_projection_current(
        &self,
        call_id: &CallId,
        id: BindingId,
        identity: &Identity,
        room_sid: &RoomSid,
        participant_sid: &waddle_sfu::ParticipantSid,
        signed_generation: Option<waddle_xmpp_core::OccupancySessionGeneration>,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let (call, identity, room_sid, participant_sid) = (
            call_id.clone(),
            identity.clone(),
            room_sid.clone(),
            participant_sid.clone(),
        );
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let current = match CallBindingStore::binding_in(tx, id)? {
                Some(binding) if binding.call_id == call => {
                    AuditTrailStore::departure_projection_current(
                        tx,
                        &binding,
                        &identity,
                        &room_sid,
                        &participant_sid,
                        signed_generation,
                    )?
                }
                _ => false,
            };
            Ok(Settle::Rollback(current))
        })
        .await
    }

    /// Capture exact durable participant evidence before provider absence
    /// I/O. The same snapshot must still hold when the terminal CAS commits.
    pub async fn participant_snapshot_for_call(
        &self,
        call_id: &CallId,
        id: BindingId,
    ) -> Result<Option<ParticipantSnapshot>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        // A read: the snapshot is compared again by the terminal CAS in its
        // own transaction, so it fences no write here.
        let mut tx = self.db.begin_read().await?;
        let Some(binding) = CallBindingStore::binding_in_interactive(&mut tx, id).await? else {
            return Ok(None);
        };
        if binding.call_id != *call_id {
            return Err(CallBindingError::InvalidRecord.into());
        }
        Ok(Some(
            AuditTrailStore::participant_snapshot_read(&mut tx, &binding).await?,
        ))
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
        let Some(snapshot) = self.participant_snapshot_for_call(call_id, id).await? else {
            return Ok(false);
        };
        self.end_observed_room_with_snapshot(
            call_id,
            id,
            room_sid,
            expected_admission_ms,
            now_ms,
            &snapshot,
        )
        .await
    }

    /// Commit a provider-confirmed end only if no participant evidence
    /// changed during the caller's absence probe.
    pub async fn end_observed_room_with_snapshot(
        &self,
        call_id: &CallId,
        id: BindingId,
        room_sid: &RoomSid,
        expected_admission_ms: i64,
        now_ms: i64,
        snapshot: &ParticipantSnapshot,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let (call, room_sid, snapshot) = (call_id.clone(), room_sid.clone(), snapshot.clone());
        let (binding, ended) =
            write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                let Some(binding) = CallBindingStore::binding_in(tx, id)? else {
                    return Ok(Settle::Rollback(None));
                };
                if binding.call_id != call {
                    return Err(CallBindingError::InvalidRecord.into());
                }
                if binding.observed_room_sid.as_ref() != Some(&room_sid) {
                    return Ok(Settle::Rollback(None));
                }
                if binding.end.is_none()
                    && AuditTrailStore::participant_snapshot(tx, &binding)? != snapshot
                {
                    return Ok(Settle::Rollback(None));
                }
                let ended = CallBindingStore::end_observed_room(
                    tx,
                    id,
                    &room_sid,
                    expected_admission_ms,
                    now_ms,
                )?;
                if ended {
                    let terminal = CallBindingStore::binding_in(tx, id)?
                        .ok_or(CallBindingError::InvalidRecord)?;
                    Self::append_terminal_lifecycle(
                        tx,
                        &terminal,
                        AuditActor::Service(AuditService::SfuWebhook),
                    )?;
                }
                Ok(Settle::Commit(Some((binding, ended))))
            })
            .await?
            .map_or((None, false), |(binding, ended)| (Some(binding), ended));
        let Some(binding) = binding else {
            return Ok(false);
        };
        if ended || binding.end.is_some() {
            self.release_projection(&binding, &mut projection);
        }
        Ok(ended)
    }

    /// Called only by the winner of a terminal binding CAS. The end,
    /// any still-joined participants, and room-effect debt share one commit.
    fn append_terminal_lifecycle(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        actor: AuditActor,
    ) -> Result<(), CallBindingAuthorityError> {
        let end = binding.end.ok_or(CallBindingError::InvalidRecord)?;
        Self::append_terminal_audit(tx, binding, actor)?;
        CallTeardownOutboxStore::append_terminal_muji_sweep(tx, binding, end.ended_at_ms)?;
        Ok(())
    }

    fn append_terminal_audit(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        actor: AuditActor,
    ) -> Result<(), CallBindingAuthorityError> {
        let end = binding.end.ok_or(CallBindingError::InvalidRecord)?;
        let (reason, leave_reason) = match end.reason {
            BindingEndReason::Completed => (
                CallEndReason::LastParticipantLeft,
                ParticipantLeaveReason::Left,
            ),
            BindingEndReason::TenantOwner => {
                (CallEndReason::TenantOwner, ParticipantLeaveReason::Removed)
            }
            BindingEndReason::DeploymentOperator => (
                CallEndReason::DeploymentOperator,
                ParticipantLeaveReason::Removed,
            ),
            BindingEndReason::SfuDrained => {
                (CallEndReason::SfuDrained, ParticipantLeaveReason::Removed)
            }
            BindingEndReason::SfuFailed => {
                (CallEndReason::SfuFailed, ParticipantLeaveReason::Removed)
            }
            BindingEndReason::Cancelled => (CallEndReason::Cancelled, ParticipantLeaveReason::Left),
        };
        AuditTrailStore::close_participants(
            tx,
            binding,
            end.ended_at_ms,
            actor.clone(),
            leave_reason,
        )?;
        let record = AuditRecord::for_binding(
            end.ended_at_ms,
            binding,
            current_trace_id(),
            CallAuditEvent::Ended {
                actor,
                sfu: SfuId::of(binding),
                reason,
                result: AuditResult::Succeeded,
            },
        )?;
        AuditTrailStore::append(tx, &record)?;
        Ok(())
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
        let attempt_now = move || {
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
            let direct = matches!(
                CallRoomOwner::parse(candidate.call_id.as_str()),
                Some(CallRoomOwner::Initiator(_))
            );
            let deadline = tokio::time::Instant::now() + DRAIN_OPERATION_TIMEOUT;
            let ForcedEndOperation {
                binding,
                claim,
                executor,
                destroyed,
                signaling_participants,
                admin_notice,
                cause,
            } = {
                let mut projection = self.projection.lock().await;
                projection.ensure_attached()?;
                let candidate_id = candidate.id;
                // Commit the irreversible drain fence independently
                // of any provider operation. Missing credentials do
                // not imply that a destructive request was issued.
                let (binding, termination) =
                    write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                        CallBindingStore::begin_due_drain(tx, candidate_id, now_ms)?;
                        let binding = CallBindingStore::binding_in(tx, candidate_id)?
                            .ok_or(CallBindingError::InvalidRecord)?;
                        Ok::<_, CallBindingAuthorityError>(
                            if binding.end.is_some()
                                || binding.termination_requested_at_ms.is_none()
                            {
                                Settle::Rollback((binding, None))
                            } else {
                                let cause = CallBindingStore::termination_cause(tx, candidate_id)?;
                                let admin_notice =
                                    if direct && matches!(cause, TerminationCause::Admin(_)) {
                                        Some(CallBindingStore::admin_end_devices(tx, candidate_id)?)
                                    } else {
                                        None
                                    };
                                Settle::Commit((binding, Some((cause, admin_notice))))
                            },
                        )
                    })
                    .await?;
                let Some((cause, admin_notice)) = termination else {
                    if binding.end.is_some() {
                        self.release_projection(&binding, &mut projection);
                    }
                    continue;
                };
                self.project(&binding, &mut projection).await?;
                let executor = self
                    .router
                    .teardown_executors()
                    .for_binding(&binding.call_id, binding.id);
                let has_executor = executor.is_some();
                let confirmed = confirmed_destroyed.contains(&binding.id);
                let (binding_id, provider_id) = (binding.id, binding.provider_id);
                // Another replica may have ended this incarnation
                // while we projected its route. The exact executor (or
                // explicit absence attestation) must exist before the
                // potentially mutating operation is reserved, which
                // happens before releasing the writer and projection.
                let reserved =
                    write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                        let current = CallBindingStore::binding_in(tx, binding_id)?
                            .ok_or(CallBindingError::InvalidRecord)?;
                        if current.end.is_some() {
                            return Ok(Settle::Rollback(Reservation::Ended));
                        }
                        let destroyed =
                            confirmed && CallBindingStore::provider_draining_in(tx, provider_id)?;
                        if (!destroyed && !has_executor) || tokio::time::Instant::now() >= deadline
                        {
                            return Ok(Settle::Rollback(Reservation::Pending));
                        }
                        let claim = CallBindingStore::claim_provider_operation(
                            tx,
                            binding_id,
                            ProviderOperationKey::Drain,
                            attempt_now(),
                        )?;
                        // An old marker is ineligible as soon as its exact
                        // operation key is replaced. Janitor/terminal settlement
                        // handles cleanup without gating the provider drain.
                        Ok::<_, CallBindingAuthorityError>(match claim {
                            Some(claim) => Settle::Commit(Reservation::Claimed(claim, destroyed)),
                            None => Settle::Rollback(Reservation::Contended),
                        })
                    })
                    .await?;
                let (claim, destroyed) = match reserved {
                    Reservation::Ended => {
                        self.release_projection(&binding, &mut projection);
                        continue;
                    }
                    Reservation::Pending => {
                        summary.pending += 1;
                        continue;
                    }
                    Reservation::Contended => continue,
                    Reservation::Claimed(claim, destroyed) => (claim, destroyed),
                };
                let signaling_participants = if direct {
                    self.router
                        .bound_sfu(&binding.call_id, binding.id)
                        .map(|sfu| sfu.service.participants_for_call(&binding.call_id))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                ForcedEndOperation {
                    binding,
                    claim,
                    executor,
                    destroyed,
                    signaling_participants,
                    admin_notice,
                    cause,
                }
            };
            let site = cause.admin_site();
            summary.attempted += 1;
            let (binding_id, provider_id) = (binding.id, binding.provider_id);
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
                    executor.force_end_bound_call(site, &binding.call_id, binding.id),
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
                    let settled =
                        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                            if destroyed
                                && !CallBindingStore::provider_draining_in(tx, provider_id)?
                            {
                                // Attestation is no longer applicable; no RPC
                                // was sent, so release this unstarted operation.
                                CallBindingStore::release_provider_operation(
                                    tx, binding_id, claim, None,
                                )?;
                                return Ok(Settle::Commit(None));
                            }
                            if !CallBindingStore::release_provider_operation(
                                tx, binding_id, claim, None,
                            )? {
                                return Ok(Settle::Rollback(None));
                            }
                            if !CallBindingStore::end_drained(tx, binding_id, attempt_now())? {
                                return Err(CallBindingError::InvalidRecord.into());
                            }
                            let terminal = CallBindingStore::binding_in(tx, binding_id)?
                                .ok_or(CallBindingError::InvalidRecord)?;
                            Self::append_terminal_lifecycle(
                                tx,
                                &terminal,
                                cause.into_audit_actor(),
                            )?;
                            Ok::<_, CallBindingAuthorityError>(Settle::Commit(Some(terminal)))
                        })
                        .await?;
                    let Some(terminal) = settled else {
                        summary.pending += 1;
                        continue;
                    };
                    self.release_projection(&binding, &mut projection);
                    tracing::info!(call_id = %binding.call_id, binding_id = %binding.id, cause = ?site, "confirmed forced call end");
                    summary.ended += 1;
                    if direct {
                        summary.direct_end_recipients.insert(
                            binding.id,
                            DirectEndRecipients {
                                signaling: signaling_participants,
                                admin_notice,
                            },
                        );
                    }
                    summary.ended_bindings.push(terminal);
                }
                Ok(Ok(_)) => {
                    // A definitive but nonterminal response is safe to
                    // retry soon; the irreversible drain fence still holds.
                    let projection = self.projection.lock().await;
                    projection.ensure_attached()?;
                    self.db
                        .write(move |tx| {
                            CallBindingStore::release_provider_operation(
                                tx,
                                binding_id,
                                claim,
                                Some(CallBindingStore::provider_retry_at(claim, attempt_now())),
                            )
                        })
                        .await?;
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
            // Capture the durable participant evidence before asking LiveKit.
            // A concurrent admission or webhook must invalidate the sample,
            // not be silently overwritten by a late occupancy result.
            let Some(snapshot) = self.exact_participant_snapshot(&candidate).await? else {
                continue;
            };
            if candidate.observed_room_sid.is_some()
                || snapshot.has_admissions()
                || crate::call_revoked_tokens::has_entries(&self.db, candidate.id).await?
            {
                let Some(executor) = self.current_executor(&candidate).await? else {
                    continue;
                };
                if let Ok(Ok(Some((sid, occupancy)))) = tokio::time::timeout(
                    DRAIN_OPERATION_TIMEOUT,
                    executor.bound_room_snapshot(
                        AdminCallSite::Reconciliation,
                        &candidate.call_id,
                        candidate.id,
                    ),
                )
                .await
                {
                    let projection = self.projection.lock().await;
                    projection.ensure_attached()?;
                    let (cand, snap) = (candidate.clone(), snapshot.clone());
                    let observed =
                        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
                            if CallBindingStore::binding_in(tx, cand.id)?.as_ref() != Some(&cand)
                                || AuditTrailStore::participant_snapshot(tx, &cand)? != snap
                            {
                                return Ok(Settle::Rollback(false));
                            }
                            // A stable room name is not proof of this incarnation.
                            // Require the already-observed exact SID, or an occupant
                            // with this binding's authenticated token attributes.
                            let attributable = cand.observed_room_sid.as_ref() == Some(&sid)
                                || occupancy
                                    .waddle
                                    .iter()
                                    .any(|p| p.binding_id == Some(cand.id));
                            if !attributable {
                                return Ok(Settle::Rollback(false));
                            }
                            let first_room = cand.observed_room_sid.is_none();
                            if first_room && !CallBindingStore::observe_room(tx, cand.id, &sid)? {
                                return Ok(Settle::Rollback(false));
                            }
                            let observed_binding = CallBindingStore::binding_in(tx, cand.id)?
                                .ok_or(CallBindingError::InvalidRecord)?;
                            crate::call_revoked_tokens::enqueue_occupancy(
                                tx,
                                &observed_binding,
                                &sid,
                                &occupancy,
                                now_ms,
                            )?;
                            AuditTrailStore::reconcile_participants(
                                tx,
                                &observed_binding,
                                &snap,
                                &sid,
                                &occupancy,
                                now_ms,
                            )?;
                            Ok::<_, CallBindingAuthorityError>(Settle::Commit(first_room))
                        })
                        .await?;
                    if observed {
                        summary.observed += 1;
                    }
                    continue;
                }
            } else if candidate.observed_room_sid.is_none() {
                // Compatibility for bindings admitted before this schema,
                // for which no authenticated participant subject was stored.
                let Some(executor) = self.current_executor(&candidate).await? else {
                    continue;
                };
                if let Ok(Ok(Some(sid))) = tokio::time::timeout(
                    DRAIN_OPERATION_TIMEOUT,
                    executor.observe_bound_room(
                        AdminCallSite::Reconciliation,
                        &candidate.call_id,
                        candidate.id,
                    ),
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
            }
            if candidate.observed_room_sid.is_some() && candidate.last_admitted_at_ms <= cutoff_ms {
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
        let Some(snapshot) = self.exact_participant_snapshot(candidate).await? else {
            return Ok(None);
        };
        let Some(executor) = self.current_executor(candidate).await? else {
            return Ok(None);
        };
        if !matches!(
            tokio::time::timeout(
                DRAIN_OPERATION_TIMEOUT,
                executor.confirm_room_absent(
                    AdminCallSite::Reconciliation,
                    &candidate.call_id,
                    candidate.id
                )
            )
            .await,
            Ok(Ok(true))
        ) {
            return Ok(None);
        }
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let cand = candidate.clone();
        let terminal = write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            if CallBindingStore::binding_in(tx, cand.id)?.as_ref() != Some(&cand)
                || AuditTrailStore::participant_snapshot(tx, &cand)? != snapshot
            {
                return Ok(Settle::Rollback(None));
            }
            let ended = if let Some(room_sid) = cand.observed_room_sid.as_ref() {
                CallBindingStore::end_observed_room(
                    tx,
                    cand.id,
                    room_sid,
                    cand.last_admitted_at_ms,
                    now_ms,
                )?
            } else {
                CallBindingStore::end_unused(
                    tx,
                    cand.id,
                    cand.last_admitted_at_ms,
                    cutoff_ms,
                    now_ms,
                )?
            };
            if !ended {
                return Ok(Settle::Rollback(None));
            }
            let terminal = CallBindingStore::binding_in(tx, cand.id)?
                .ok_or(CallBindingError::InvalidRecord)?;
            Self::append_terminal_lifecycle(
                tx,
                &terminal,
                AuditActor::Service(AuditService::SfuReconciliation),
            )?;
            Ok::<_, CallBindingAuthorityError>(Settle::Commit(Some(terminal)))
        })
        .await?;
        if terminal.is_some() {
            self.release_projection(candidate, &mut projection);
        }
        Ok(terminal)
    }

    /// The durable participant evidence of `candidate`, if it is still the
    /// exact current binding. Read before provider I/O and compared again
    /// when the result commits.
    async fn exact_participant_snapshot(
        &self,
        candidate: &CallBinding,
    ) -> Result<Option<ParticipantSnapshot>, CallBindingAuthorityError> {
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        // A read: the terminal CAS compares the snapshot again in its own
        // transaction.
        let mut tx = self.db.begin_read().await?;
        if CallBindingStore::binding_in_interactive(&mut tx, candidate.id)
            .await?
            .as_ref()
            != Some(candidate)
        {
            return Ok(None);
        }
        Ok(Some(
            AuditTrailStore::participant_snapshot_read(&mut tx, candidate).await?,
        ))
    }

    async fn retire_drained_providers(&self) -> Result<(), CallBindingAuthorityError> {
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let providers = self.store.providers().await?;
        let retired = self
            .db
            .write(move |tx| {
                let mut retired = Vec::new();
                for provider in providers {
                    if provider.state == ProviderState::Retired
                        || (matches!(provider.state, ProviderState::Draining { .. })
                            && CallBindingStore::retire_provider(tx, provider.id)?)
                    {
                        retired.push(provider.id);
                    }
                }
                Ok::<_, CallBindingAuthorityError>(retired)
            })
            .await?;
        for id in retired {
            projection.providers.remove(&id);
        }
        Ok(())
    }

    /// Deliver a best-effort direct-call end notice only while no successor
    /// exists. `publish` runs as a step of the writer command that fences new
    /// admission, on the tenant's writer thread: it must only enqueue onto
    /// in-memory state and never await, perform provider or transport I/O,
    /// or wait for the writer.
    pub async fn with_terminal_direct_notice(
        &self,
        binding: &CallBinding,
        publish: impl FnOnce() + Send + 'static,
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
        let expected = binding.clone();
        write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            let exact_terminal = CallBindingStore::binding_in(tx, expected.id)?
                .is_some_and(|record| record == expected && record.end.is_some());
            if !exact_terminal || CallBindingStore::has_active_binding_in(tx, &expected.call_id)? {
                return Ok(Settle::Rollback(false));
            }
            publish();
            Ok(Settle::Commit(true))
        })
        .await
    }

    /// End a call whose start failed before any token was issued, so that it
    /// does not hold a room slot. Does nothing once anyone else was admitted.
    /// Nobody was in the call, so the room owes no Muji sweep: occupants who
    /// have advertised may still start it.
    pub async fn end_unpublished(
        &self,
        binding: &CallBinding,
        now_ms: i64,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let mut projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let id = binding.id;
        let ended = write_settled::<_, CallBindingAuthorityError, _>(&self.db, move |tx| {
            if !CallBindingStore::end_unpublished(tx, id, now_ms)? {
                return Ok(Settle::Rollback(false));
            }
            let terminal =
                CallBindingStore::binding_in(tx, id)?.ok_or(CallBindingError::InvalidRecord)?;
            Self::append_terminal_audit(
                tx,
                &terminal,
                AuditActor::Service(AuditService::SignalingCleanup),
            )?;
            Ok(Settle::Commit(true))
        })
        .await?;
        if ended {
            self.release_projection(binding, &mut projection);
        }
        Ok(ended)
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
        let id = binding.id;
        let ended = self
            .db
            .write(move |tx| {
                let ended = CallBindingStore::end(tx, id, now_ms, reason)?;
                if ended {
                    let terminal = CallBindingStore::binding_in(tx, id)?
                        .ok_or(CallBindingError::InvalidRecord)?;
                    Self::append_terminal_lifecycle(
                        tx,
                        &terminal,
                        AuditActor::Service(AuditService::SfuReconciliation),
                    )?;
                }
                Ok::<_, CallBindingAuthorityError>(ended)
            })
            .await?;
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
