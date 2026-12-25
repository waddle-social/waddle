//! Concrete [`crate::SfuService`] impl backed by a LiveKit deployment.
//!
//! Keeps an in-memory registry of active calls keyed by [`CallId`]
//! containing the set of joined [`Identity`] values, used by the MUC
//! focus path to decide when a call has ended.

use crate::config::ApiSecret;
use crate::LiveParticipant;
use crate::LiveParticipantsFuture;
use crate::ParticipantPreparationError;
use crate::ParticipantRegistrationExpectation;
use crate::PendingMediaRetirement;
use crate::ReconcileFuture;
use crate::ReconcilePassSummary;
use crate::SidEvidence;
use crate::UnboundOccupantPolicy;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use futures::stream;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore};
use waddle_xmpp_core::OccupancySessionGeneration;

use crate::admin::{
    admin_base_url_from_ws, AdminCallObserver, AdminCallSite, CaptionProbeAdmin, ListedRoom,
    ListedRoomName, LiveKitAdmin, ReqwestLiveKitAdmin, TrackMuteOutcome,
};
use crate::call::{
    CallBindingId, CallGeneration, CallId, CallState, CallTeardownIntentLite, Identity,
    MediaAccess, MediaAccessCounts, MediaCapabilities, ObservedCallSids, ParticipantRemovalCause,
    ParticipantSid, RoomSid, SessionBinding, SessionScopedTeardown, SidObservationDirection,
    SidObservationDisposition, TeardownDisposition, TeardownTargetLite, TrackSid,
};
use crate::config::{SfuConfig, WebsocketUrl};
use crate::error::SfuError;
use crate::publications::ParticipantPublications;
use crate::revocation::JtiHash;
use crate::service::SessionPublication;
use crate::tenant_calls::{CallRoomOwner, CallTenantScope, MintGrant};
use crate::token::{mint_join_token, IssuedJti, JoinToken, Jti, MintInputs};
use crate::turn::{mint_turn_credential, TurnCredential, TurnHost};
use crate::SfuService;

mod hangup;
pub use self::hangup::{HangupPersistence, HangupRequest, SessionRegistration, TeardownOutbox};
mod revocations;
use self::revocations::{PendingEjections, RevocationReporter};

/// Upper bound on outstanding (un-revoked) JTIs tracked per
/// `(call, identity)`. A participant should never be sitting on more
/// than a handful of concurrent tokens — every explicit setup mints a
/// fresh one and the previous one is supposed to drop. The cap turns
/// a buggy client (or a malicious one trying to wedge the tracker)
/// from an unbounded memory leak into a strict FIFO: the oldest
/// outstanding JTI is moved into expiring revocation bookkeeping at the cap.
pub(crate) const MAX_ISSUED_PER_PARTICIPANT: usize = 16;

/// Upper bound on concurrent LiveKit admin REST calls in flight.
/// `unregister_call_participant` fires-and-forgets these from the
/// teardown hot path; with one HTTP round-trip + 5s timeout per call
/// a burst of session-terminates would otherwise spawn arbitrarily
/// many reqwest tasks. The semaphore is a fixed-size FIFO valve.
const ADMIN_CONCURRENCY: usize = 32;

/// Attempts allowed for a grant *downgrade* push. Losing voice must
/// actually reach LiveKit — a single dropped request would leave a
/// de-voiced occupant publishing — so a transient failure is retried a
/// few times before the warn-and-give-up path.
const GRANT_DOWNGRADE_ATTEMPTS: u32 = 3;

/// Linear backoff base between grant-downgrade attempts.
const GRANT_RETRY_BACKOFF: StdDuration = StdDuration::from_millis(250);

/// Grace window after registration before a participant becomes
/// eligible for ghost reconciliation. The registry is populated at
/// Jingle `session-initiate` — *before* the client actually connects
/// its WebSocket to LiveKit — so a freshly-registered participant is
/// legitimately absent from LiveKit's `ListParticipants` for the few
/// seconds it takes to ring + connect. Sweeping inside that window
/// would tear down a call that is still coming up; this grace period
/// keeps reconciliation to genuinely stale entries.
pub const RECONCILE_GRACE_SECONDS: i64 = 120;

/// Number of consecutive reconciliation passes a participant must be
/// observed absent from LiveKit before being swept (#1127). One
/// not-found observation is a weak signal: a LiveKit pod restart makes
/// a single pass report every room as gone while clients silently
/// reconnect and media keeps flowing. Requiring absence across two
/// consecutive passes turns the sweep into "confirmed gone for a full
/// reconcile interval" while still reaping genuinely departed
/// participants within ~2 passes.
pub(crate) const RECONCILE_ABSENT_PASSES: u32 = 2;

/// Generation tombstones survive a fully-cleared call long enough to
/// fence delayed teardown effects and quick rejoins across replicas.
const GENERATION_TOMBSTONE_TTL_HOURS: i64 = 25;

/// Maximum concurrent `ListParticipants` probes in one reconcile pass.
/// Each probe has a five-second HTTP timeout. Eight-way fan-out reduces
/// a pathological 100-room all-timeout pass from 500 seconds serially to
/// 13 waves (about 65 seconds), and keeps it under the 60-second interval
/// whenever at least one wave completes before the hard timeout.
pub const RECONCILE_CONCURRENCY: usize = 8;

#[derive(Debug, Clone)]
struct ParticipantState {
    /// Changes with registration, token publication, or observed incarnation.
    /// Occupancy alone cannot distinguish absence from an unbound restoration.
    registration_revision: uuid::Uuid,
    /// Only an authorized registration or token refresh can supersede a
    /// pending hangup. Learning the first provider SIDs does not.
    signaling_revision: uuid::Uuid,
    participant_sid: Option<ParticipantSid>,
    /// Provider-observed generation of the connected media, never MUC authority.
    media_generation: Option<OccupancySessionGeneration>,
    /// When `participant_sid` was last written from a live observation
    /// (join webhook or occupancy probe). Lets the reconcile probe
    /// advance a stale sid without ever rolling back a newer webhook
    /// observation (#1612 review round 9).
    participant_sid_observed_at: Option<DateTime<Utc>>,
    /// The producing EVENT's `createdAt` for the stored sid, when the
    /// webhook envelope supplied one. Event-clock lineage (distinct
    /// from the local-clock stamp above): a redelivered stale join is
    /// refused when its event time does not postdate this (#1612
    /// review round 12).
    participant_sid_event_at: Option<DateTime<Utc>>,
    /// Set when a join carrying a DIFFERENT sid arrived with an event
    /// time EQUAL to the stored lineage: whole-second `createdAt`
    /// cannot order the two, so neither sid is authoritative. While
    /// contested, a leave matching the stored fence is deferred rather
    /// than executed — a delayed old leave must not clear a live
    /// same-second reconnect. Cleared by the occupancy reconcile once
    /// a probe STARTED AFTER the ambiguity arose confirms which sid is
    /// live, or by a strictly newer join (#1612 review round 14).
    participant_sid_contested_at: Option<DateTime<Utc>>,
    first_registered_at: DateTime<Utc>,
    registered_without_mint: bool,
    /// The signaling-session identifier (Jingle sid) that produced
    /// this registration, when the Jingle layer bound one (#1608).
    /// `None` for webhook/probe-restored registrations, which never
    /// saw the signaling leg.
    session: Option<SessionBinding>,
    /// The MUC occupant-session generation that produced this
    /// registration (#1703). `None` for non-MUC registrations and
    /// webhook/probe-restored entries.
    occupant_session: Option<OccupancySessionGeneration>,
    /// Whether this participant may publish, as last minted or pushed here
    /// or read from the SFU's roster; `None` when this process knows none of
    /// those. It feeds the capacity gauge only and never authorizes anything.
    media_access: Option<MediaAccess>,
    /// When `media_access` was last written, so a roster sampled before a
    /// newer local grant cannot put the older value back.
    media_access_observed_at: Option<DateTime<Utc>>,
}

/// Provider observations may change during preparation; the signaling request
/// must remain anchored to the same logical registration across both attempts.
#[derive(Clone, PartialEq, Eq)]
struct PreparationAnchor {
    session: Option<SessionBinding>,
    occupant: Option<OccupancySessionGeneration>,
}

impl PreparationAnchor {
    fn from_participant(participant: Option<&ParticipantState>) -> Option<Self> {
        participant.and_then(|participant| {
            (participant.session.is_some() || participant.occupant_session.is_some()).then(|| {
                Self {
                    session: participant.session.clone(),
                    occupant: participant.occupant_session,
                }
            })
        })
    }
}

impl ParticipantState {
    fn new(first_registered_at: DateTime<Utc>) -> Self {
        let revision = uuid::Uuid::new_v4();
        Self {
            registration_revision: revision,
            signaling_revision: revision,
            participant_sid: None,
            media_generation: None,
            participant_sid_observed_at: None,
            participant_sid_event_at: None,
            participant_sid_contested_at: None,
            first_registered_at,
            registered_without_mint: false,
            session: None,
            occupant_session: None,
            media_access: None,
            media_access_observed_at: None,
        }
    }

    fn restored(
        first_registered_at: DateTime<Utc>,
        participant_sid: Option<ParticipantSid>,
        media_generation: Option<OccupancySessionGeneration>,
    ) -> Self {
        let revision = uuid::Uuid::new_v4();
        Self {
            registration_revision: revision,
            signaling_revision: revision,
            participant_sid_observed_at: participant_sid.is_some().then_some(first_registered_at),
            participant_sid_event_at: None,
            participant_sid_contested_at: None,
            participant_sid,
            media_generation,
            first_registered_at,
            registered_without_mint: true,
            session: None,
            occupant_session: None,
            media_access: None,
            media_access_observed_at: None,
        }
    }

    /// A fresh registration sourced from a webhook observation. Unlike
    /// [`Self::restored`] (probe/adoption results, which carry no event
    /// clock), this preserves the producing event's `createdAt` so the
    /// stored sid starts with its event lineage — without it, the next
    /// same-second join would skip both lineage gates and overwrite the
    /// fence (#1612 review round 14).
    fn observed(first_registered_at: DateTime<Utc>, observed_sids: &ObservedCallSids) -> Self {
        Self {
            participant_sid_event_at: observed_sids
                .participant_sid
                .is_some()
                .then_some(observed_sids.observed_event_at)
                .flatten(),
            ..Self::restored(
                first_registered_at,
                observed_sids.participant_sid.clone(),
                observed_sids.media_generation,
            )
        }
    }

    fn advance_registration_revision(&mut self) {
        self.registration_revision = uuid::Uuid::new_v4();
    }

    fn note_media_access(&mut self, media_access: MediaAccess, now: DateTime<Utc>) {
        self.media_access = Some(media_access);
        self.media_access_observed_at = Some(now);
    }
}

/// Registration captured before a reconciliation probe starts.
struct RegistrationSnapshot {
    identity: Identity,
    revision: uuid::Uuid,
}

#[derive(Debug, Clone)]
struct CallEntry {
    binding_id: Option<CallBindingId>,
    generation: CallGeneration,
    /// When this entry was created. Guards the listing-learn arm for
    /// sid-less entries: a fresh same-name rejoin entry created AFTER a
    /// `ListRooms` request went out must not learn that snapshot's (old
    /// incarnation) sid (#1612 review round 9).
    created_at: DateTime<Utc>,
    room_sid: Option<RoomSid>,
    /// When `room_sid` was last written from a live observation (join
    /// webhook, adoption, or listing rotation). Guards reconcile-time
    /// rotation: a `ListRooms` snapshot taken BEFORE a webhook already
    /// advanced the sid must not roll the fence back to the stale
    /// incarnation (#1612 review round 8).
    room_sid_observed_at: Option<DateTime<Utc>>,
    participants: HashMap<Identity, ParticipantState>,
}

#[derive(Debug, Clone, Copy)]
struct GenerationEntry {
    last_generation: u64,
    last_cleared_at: Option<DateTime<Utc>>,
}

impl GenerationEntry {
    fn new(last_generation: u64) -> Self {
        Self {
            last_generation,
            last_cleared_at: None,
        }
    }

    fn next_generation(&mut self, floor: u64) -> CallGeneration {
        self.last_generation = self.last_generation.max(floor) + 1;
        self.last_cleared_at = None;
        CallGeneration::new(self.last_generation)
    }

    fn current_generation(&self) -> Option<CallGeneration> {
        (self.last_generation > 0).then(|| CallGeneration::new(self.last_generation))
    }

    fn mark_cleared(&mut self, generation: CallGeneration, cleared_at: DateTime<Utc>) {
        self.last_generation = self.last_generation.max(generation.as_u64());
        self.last_cleared_at = Some(cleared_at);
    }

    fn tombstone_expired(&self, cutoff: DateTime<Utc>) -> bool {
        self.last_cleared_at
            .is_some_and(|cleared_at| cleared_at <= cutoff)
    }
}

/// Shared registry of in-call participants. Held in an `Arc` so the
/// spawned admin teardown future can re-check membership before
/// firing `DeleteRoom`, closing the race where a fresh joiner
/// re-creates the call between local-clear and the remote evict.
type CallRegistry = Arc<DashMap<CallId, CallEntry>>;

/// Remember the grant just minted or pushed for a participant this process
/// has registered. One it has not registered is left to reconciliation.
fn note_media_access(
    calls: &CallRegistry,
    call_id: &CallId,
    identity: &Identity,
    media_access: MediaAccess,
) {
    if let Some(mut entry) = calls.get_mut(call_id) {
        if let Some(participant) = entry.participants.get_mut(identity) {
            participant.note_media_access(media_access, Utc::now());
        }
    }
}
type CallBindings = Arc<DashMap<CallId, CallBindingId>>;

/// Key identifying one participant within one call across the
/// per-participant side tables.
type ParticipantKey = (CallId, Identity);
type IssuedTokens = Arc<DashMap<ParticipantKey, Vec<IssuedJti>>>;
type RevokedTokens = Arc<DashMap<Jti, DateTime<Utc>>>;

fn retirement_intent(
    call_id: &CallId,
    binding_id: Option<CallBindingId>,
    identity: &Identity,
    room_sid: Option<RoomSid>,
    participant_sid: Option<ParticipantSid>,
    media_generation: Option<OccupancySessionGeneration>,
) -> Option<CallTeardownIntentLite> {
    if participant_sid.is_none() && media_generation.is_none() {
        return None;
    }
    Some(CallTeardownIntentLite {
        call_id: call_id.clone(),
        binding_id,
        target: TeardownTargetLite::DisplacedParticipant {
            identity: identity.clone(),
            participant_sid,
        },
        generation: None,
        room_sid,
        occupant_session: media_generation,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    })
}

/// Per-participant serialization for grant pushes. Shared with the
/// spawned admin tasks so only one `UpdateParticipant` per participant
/// is ever in flight.
type GrantLocks = Arc<DashMap<ParticipantKey, Arc<tokio::sync::Mutex<()>>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DesiredGrant {
    Inline(MediaCapabilities),
    /// A durable executor owns the exact binding check and confirmation
    /// for this value. A background writer must never consume it.
    Confirmed(uuid::Uuid),
}

type DesiredGrants = Arc<DashMap<ParticipantKey, DesiredGrant>>;

fn take_inline_grant(desired: &DesiredGrants, key: &ParticipantKey) -> Option<MediaCapabilities> {
    match desired
        .remove_if(key, |_, grant| matches!(grant, DesiredGrant::Inline(_)))
        .map(|(_, grant)| grant)
    {
        Some(DesiredGrant::Inline(capabilities)) => Some(capabilities),
        _ => None,
    }
}

fn confirmed_grant_pending(desired: &DesiredGrants, key: &ParticipantKey) -> bool {
    desired
        .get(key)
        .is_some_and(|grant| matches!(*grant, DesiredGrant::Confirmed(_)))
}

/// Remove only this durable writer's own marker, and reap its shared
/// serialization entry on every return path (including cancellation).
struct ConfirmedGrant {
    key: ParticipantKey,
    ticket: uuid::Uuid,
    lock: Arc<tokio::sync::Mutex<()>>,
    locks: GrantLocks,
    desired: DesiredGrants,
}

impl ConfirmedGrant {
    fn is_current(&self) -> bool {
        self.desired
            .get(&self.key)
            .is_some_and(|grant| *grant == DesiredGrant::Confirmed(self.ticket))
    }
}

impl Drop for ConfirmedGrant {
    fn drop(&mut self) {
        self.desired.remove_if(&self.key, |_, grant| {
            *grant == DesiredGrant::Confirmed(self.ticket)
        });
        reap_grant_lock(&self.locks, &self.key);
    }
}

/// Drop a `(call, identity)` grant lock once this task is the last
/// holder, so the map cannot grow without bound.
///
/// The count to compare against is 2, not 1: the map holds one `Arc`
/// and the calling task holds its own clone. Callers MUST have dropped
/// their `MutexGuard` first — the guard borrows the `Arc`, so a live
/// guard means a live reference.
fn reap_grant_lock(locks: &GrantLocks, key: &ParticipantKey) {
    locks.remove_if(key, |_, held| Arc::strong_count(held) == 2);
}

/// Result of [`LiveKitSfu::clear_local_state`].
#[derive(Debug, Clone)]
struct ClearOutcome {
    /// `identity` was actually registered against the call.
    was_present: bool,
    /// The call entry was removed because it was empty at the moment
    /// of the atomic conditional removal — i.e. we (and nobody
    /// concurrent) hold no participant for it any more. Only this
    /// flag may gate a `DeleteRoom` (#1129).
    emptied: bool,
    binding_id: Option<CallBindingId>,
    generation: CallGeneration,
    room_sid: Option<RoomSid>,
    participant_sid: Option<ParticipantSid>,
    /// The signaling-session binding the removed registration carried
    /// (#1608). Travels with the scheduled remote teardown so a rejoin
    /// that re-registers the same identity under a NEW session before
    /// the spawned/durable removal executes is refused by the
    /// executor's rebind check instead of being ejected.
    removed_session: Option<SessionBinding>,
    removed_occupant_session: Option<OccupancySessionGeneration>,
    /// The caller's unbound-registration policy, carried into the durable
    /// removal so a confirmed departure keeps its authority (#1703).
    unbound_occupant: UnboundOccupantPolicy,
    /// Participants still registered after the clear.
    remaining: usize,
}

/// The fence evidence a scheduled remote teardown carries (#1608):
/// everything the executor may check before the destructive admin
/// call. Bundled so the schedule call sites stay reviewable.
struct RemoteTeardownEvidence {
    binding_id: Option<CallBindingId>,
    generation: Option<CallGeneration>,
    room_sid: Option<RoomSid>,
    participant_sid: Option<ParticipantSid>,
    /// The signaling-session binding the removed registration carried:
    /// a rejoin that re-registers the same identity under a NEW
    /// session before the spawned/durable removal executes is refused
    /// by the executor's rebind check instead of being ejected.
    session: Option<SessionBinding>,
    occupant_session: Option<OccupancySessionGeneration>,
    unbound_occupant: UnboundOccupantPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidGuardDisposition {
    Applied { participant_rejoined: bool },
    RoomRotationPending,
    StaleSid,
}

#[derive(Debug, Clone)]
enum ClearDisposition {
    Cleared(ClearOutcome),
    NeedsRoom,
    NoCall,
    StaleSid,
    /// The stored session binding rejected the presented signaling
    /// session identifier; nothing was mutated (#1608).
    SessionMismatch,
}

/// Registration precondition for [`LiveKitSfu::clear_local_state`]
/// (#1608/#1703). Checked under the same call-entry guard as the
/// removal, so gate and clear are one atomic step.
#[derive(Clone, Copy)]
enum SessionGate<'a> {
    /// No session constraint: webhook-driven clears, reconciliation
    /// sweeps, and plain unregisters, whose authority is membership
    /// (the participant verifiably left) rather than a signaling
    /// stanza that could be a stale replay.
    Any,
    /// Explicit removal requires a local registration for the identity.
    /// Otherwise the caller must recheck current room authorization.
    Tracked,
    /// Clear only when the stored binding accepts the presented
    /// identifier: an unbound registration accepts anything, a bound
    /// registration requires equality. `Presented(None)` models a sid
    /// that could not become a binding — it can never match a bound
    /// session.
    Presented(Option<&'a SessionBinding>),
    /// Roll back only the exact publication made by this authorization attempt.
    Registration(uuid::Uuid),
    Persisted(&'a hangup::Departure),
    /// Clear only when the stored occupant generation is exactly
    /// `Some(presented)`; an UNBOUND registration is cleared only when the
    /// caller's `unbound` policy says its evidence allows it (#1703).
    Occupant {
        presented: OccupancySessionGeneration,
        unbound: UnboundOccupantPolicy,
        /// The #1608 sid rule, applied alongside the generation rule.
        sid: SidEvidence<'a>,
    },
}

impl SessionGate<'_> {
    fn accepts(self, participant: Option<&ParticipantState>) -> bool {
        match self {
            Self::Any => true,
            Self::Tracked => participant.is_some(),
            Self::Persisted(departure) => {
                participant.map(|p| p.signaling_revision) == departure.revision
                    && participant.is_none_or(|p| departure.matches_media(p))
            }
            Self::Registration(expected) => {
                participant.is_some_and(|state| state.registration_revision == expected)
            }
            Self::Presented(presented) => participant
                .and_then(|state| state.session.as_ref())
                .is_none_or(|bound| presented == Some(bound)),
            Self::Occupant {
                presented,
                unbound,
                sid,
            } => {
                let matches = match participant.and_then(|state| state.occupant_session) {
                    Some(current) => current == presented,
                    None => unbound == UnboundOccupantPolicy::TearDown,
                };
                matches && sid.accepts(participant.and_then(|state| state.session.as_ref()))
            }
        }
    }
}

/// A sink reports completion only after the authoritative durable insert
/// succeeds. The alternative is a definitively abandoned report (for example,
/// because the owner was removed), never a transient storage failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownPersistenceOutcome {
    Persisted,
    Abandoned,
}

pub type TeardownFailureSink = Arc<
    dyn Fn(
            CallTeardownIntentLite,
        ) -> Pin<Box<dyn Future<Output = TeardownPersistenceOutcome> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct TeardownReporter {
    runtime: Option<Handle>,
    sink: Option<TeardownFailureSink>,
    outbox: Option<TeardownOutbox>,
    state: Arc<Mutex<TeardownReporterState>>,
    wake: Arc<Notify>,
}

#[derive(Default)]
struct TeardownReporterState {
    running: bool,
    pending: HashSet<CallTeardownIntentLite>,
    jobs: Vec<futures::future::BoxFuture<'static, ()>>,
    departures: HashMap<(CallTeardownIntentLite, Option<uuid::Uuid>), crate::TeardownReceipt>,
    /// Keep receipts while a sink is in flight or unavailable. Draining the
    /// dispatch queue must not hide an obligation from the reply barrier.
    unpersisted: HashMap<CallTeardownIntentLite, uuid::Uuid>,
}

impl TeardownReporter {
    /// Data-only staging is safe under the registration lock. It never calls
    /// a sink, starts a task, or acquires a call-registry guard.
    fn stage(
        &self,
        intents: impl IntoIterator<Item = CallTeardownIntentLite>,
    ) -> Vec<PendingMediaRetirement> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        let mut receipts = Vec::new();
        for intent in intents {
            let receipt_id = uuid::Uuid::new_v4();
            state.unpersisted.insert(intent.clone(), receipt_id);
            state.pending.insert(intent.clone());
            receipts.push(PendingMediaRetirement { intent, receipt_id });
        }
        receipts
    }

    fn acknowledge(state: &mut TeardownReporterState, receipt: &PendingMediaRetirement) {
        if state.unpersisted.get(&receipt.intent) == Some(&receipt.receipt_id) {
            state.unpersisted.remove(&receipt.intent);
            state.pending.remove(&receipt.intent);
        }
    }

    fn pending_media_retirements(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        state
            .unpersisted
            .iter()
            .filter(|(intent, _)| {
                &intent.call_id == call_id
                    && matches!(&intent.target,
                        TeardownTargetLite::DisplacedParticipant { identity: candidate, .. }
                        if candidate == identity)
            })
            .map(|(intent, receipt_id)| PendingMediaRetirement {
                intent: intent.clone(),
                receipt_id: *receipt_id,
            })
            .collect()
    }

    fn pending_participant_removals(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        state.unpersisted.iter().filter(|(intent, _)| {
            &intent.call_id == call_id
                && matches!(&intent.target, TeardownTargetLite::RemovedParticipant { identity: candidate, .. } if candidate == identity)
        }).map(|(intent, receipt_id)| PendingMediaRetirement {
            intent: intent.clone(),
            receipt_id: *receipt_id,
        }).collect()
    }

    fn acknowledge_media_retirement(&self, receipt: &PendingMediaRetirement) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        Self::acknowledge(&mut state, receipt);
    }

    fn take_dispatch_batch(
        state: &mut TeardownReporterState,
        in_flight: &HashSet<CallTeardownIntentLite>,
    ) -> Vec<PendingMediaRetirement> {
        let ready = state
            .pending
            .iter()
            .filter(|intent| !in_flight.contains(*intent))
            .cloned()
            .collect::<Vec<_>>();
        for intent in &ready {
            state.pending.remove(intent);
        }
        ready
            .into_iter()
            .filter_map(|intent| {
                state
                    .unpersisted
                    .get(&intent)
                    .map(|receipt_id| PendingMediaRetirement {
                        receipt_id: *receipt_id,
                        intent,
                    })
            })
            .collect()
    }

    /// Invoke sinks only after the caller releases registration/token locks.
    fn dispatch(&self, ordered: Vec<PendingMediaRetirement>) {
        let Some(sink) = &self.sink else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                for receipt in &ordered {
                    if state.unpersisted.get(&receipt.intent) == Some(&receipt.receipt_id) {
                        state.pending.remove(&receipt.intent);
                    }
                }
            }
            // Synchronous embedders have always observed participant teardown
            // before its room teardown. Keep the report's input order here;
            // the asynchronous worker still coalesces its pending HashSet.
            for receipt in ordered {
                // A dropped future has not persisted anything. Retain its
                // receipt for the asynchronous reply barrier or later retry.
                drop(sink(receipt.intent));
            }
            return;
        };
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            if state.running {
                self.wake.notify_one();
                return;
            }
            if state.pending.is_empty() && state.jobs.is_empty() {
                return;
            }
            state.running = true;
        }
        let state = Arc::clone(&self.state);
        let sink = Arc::clone(sink);
        let wake = Arc::clone(&self.wake);
        let tracker = self.outbox.as_ref().map(|outbox| (outbox.track)());
        runtime.spawn(async move {
            let _tracker = tracker;
            let mut departures = FuturesUnordered::new();
            // Drive one future per distinct in-flight intent in a single
            // worker, not one spawned task per intent. A blocked tenant's
            // persistence supervisor cannot delay another tenant on this SFU.
            let mut in_flight = HashSet::new();
            let mut attempts = FuturesUnordered::new();
            loop {
                let batch = {
                    let mut state = state
                        .lock()
                        .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                    departures.extend(state.jobs.drain(..));
                    if state.pending.is_empty() && attempts.is_empty() && departures.is_empty() {
                        state.running = false;
                        break;
                    }
                    Self::take_dispatch_batch(&mut state, &in_flight)
                };
                for receipt in batch {
                    in_flight.insert(receipt.intent.clone());
                    let attempt = sink(receipt.intent.clone());
                    attempts.push(async move { (receipt, attempt.await) });
                }
                tokio::select! {
                    Some((receipt, outcome)) = attempts.next(), if !attempts.is_empty() => {
                        in_flight.remove(&receipt.intent);
                        let mut state = state
                            .lock()
                            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                        match outcome {
                            TeardownPersistenceOutcome::Persisted => Self::acknowledge(&mut state, &receipt),
                            TeardownPersistenceOutcome::Abandoned => {
                                // A removed owner cannot publish a token, but
                                // ordinary eviction is reversible. Preserve
                                // displaced-media receipts for a later direct
                                // publication barrier, even on abandonment.
                                if !matches!(&receipt.intent.target, TeardownTargetLite::DisplacedParticipant { .. })
                                    && state.unpersisted.get(&receipt.intent) == Some(&receipt.receipt_id)
                                {
                                    state.unpersisted.remove(&receipt.intent);
                                }
                            }
                        }
                    }
                    Some(()) = departures.next(), if !departures.is_empty() => {}
                    () = wake.notified() => {}
                }
            }
        });
    }

    fn report(&self, intents: impl IntoIterator<Item = CallTeardownIntentLite>) {
        let staged = self.stage(intents);
        self.dispatch(staged);
    }
}

/// Result of an idempotent LiveKit teardown attempt. `StaleGeneration` and
/// `Occupied` are successful no-ops and must not be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownExecution {
    Executed,
    StaleGeneration,
    Occupied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeardownGuard {
    Proceed,
    Stale,
    Unresolved,
}

/// Credential/endpoint settings and the admin client that uses them are one
/// publication unit. Old handles keep the registry, not an old signing key.
struct SfuCredentialSnapshot {
    config: SfuConfig,
    admin: Arc<dyn LiveKitAdmin>,
    caption_probe_admin: Option<Arc<dyn CaptionProbeAdmin>>,
}

type SfuCredentialSlot = Arc<RwLock<Arc<SfuCredentialSnapshot>>>;

fn credential_snapshot(slot: &SfuCredentialSlot) -> Arc<SfuCredentialSnapshot> {
    // The lock guards only an Arc swap; no provider I/O or user callbacks
    // execute under it. Credential publication is authority state: on poison
    // fail stop rather than relying on an uncertain credential snapshot.
    Arc::clone(
        &slot
            .read()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison),
    )
}

/// Validated, staged credential rotation for an unchanged media endpoint.
/// Dropping it does not change the running SFU, e.g. if a candidate routing
/// table is rejected after its credentials were read.
pub struct PreparedSfuRotation {
    credentials: SfuCredentialSlot,
    next: Arc<SfuCredentialSnapshot>,
}

impl PreparedSfuRotation {
    pub fn activate(self) {
        let previous = {
            let mut current = self
                .credentials
                .write()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            std::mem::replace(&mut *current, self.next)
        };
        // Dropping a transport client or zeroizing a key is not part of the
        // publication critical section.
        drop(previous);
    }
}

impl std::fmt::Debug for PreparedSfuRotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSfuRotation")
            .finish_non_exhaustive()
    }
}

/// Cloneable admin executor shared by the inline path and durable outbox
/// drainers. It owns no persistence policy.
#[derive(Clone)]
pub struct LiveKitTeardownExecutor {
    credentials: SfuCredentialSlot,
    calls: CallRegistry,
    bindings: CallBindings,
    binding_changes: Arc<Mutex<()>>,
    issued: IssuedTokens,
    revoked: RevokedTokens,
    desired_grants: DesiredGrants,
    grant_locks: GrantLocks,
    admin_permits: Arc<Semaphore>,
    reconcile_pass_completed: Arc<AtomicBool>,
    allow_missing_entry_before_reconcile: bool,
}

impl LiveKitTeardownExecutor {
    fn binding_matches(&self, call_id: &CallId, expected: Option<CallBindingId>) -> bool {
        self.bindings.get(call_id).map(|binding| *binding) == expected
    }

    /// Converge the authoritative grant on the exact durable binding.
    /// The caller holds that identity's admission reservation until this
    /// operation settles. A room name or a stale local registry is not
    /// sufficient evidence for a provider update.
    pub async fn update_bound_participant_capabilities(
        &self,
        call_id: &CallId,
        binding_id: CallBindingId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) -> Result<TeardownExecution, SfuError> {
        let grant = {
            let _binding = self
                .binding_changes
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            if !self.binding_matches(call_id, Some(binding_id)) {
                return Ok(TeardownExecution::StaleGeneration);
            }
            let key = (call_id.clone(), identity.clone());
            let ticket = uuid::Uuid::new_v4();
            let lock = self
                .grant_locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone();
            self.desired_grants
                .insert(key.clone(), DesiredGrant::Confirmed(ticket));
            ConfirmedGrant {
                key,
                ticket,
                lock,
                locks: Arc::clone(&self.grant_locks),
                desired: Arc::clone(&self.desired_grants),
            }
        };
        let _serialized = grant.lock.lock().await;
        let Ok(_permit) = self.admin_permits.acquire().await else {
            return Ok(TeardownExecution::Occupied);
        };
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        if !grant.is_current() {
            return Ok(TeardownExecution::Occupied);
        }
        let admin = self.admin();
        let occupancy = admin
            .room_occupancy(AdminCallSite::VoiceGrant, call_id)
            .await?;
        let observed = occupancy
            .waddle
            .iter()
            .find(|live| &live.identity == identity);
        {
            // Preserve local token revocation semantics even when the
            // participant has disappeared but outstanding tokens exist.
            // Hold the local projection lock only for this synchronous
            // check and revocation, never across a provider call.
            let _binding = self
                .binding_changes
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            if !self.binding_matches(call_id, Some(binding_id)) {
                return Ok(TeardownExecution::StaleGeneration);
            }
            if !grant.is_current() {
                return Ok(TeardownExecution::Occupied);
            }
            if observed.is_some_and(|live| live.binding_id != Some(binding_id)) {
                return Ok(TeardownExecution::StaleGeneration);
            }
            if capabilities.is_listen_only() {
                if let Some((_, issued)) = self.issued.remove(&grant.key) {
                    for issued in issued {
                        self.revoked.insert(issued.jti, issued.exp);
                    }
                }
                let now = Utc::now();
                self.revoked.retain(|_, exp| *exp > now);
            }
        }
        if observed.is_some() {
            admin
                .update_participant(AdminCallSite::VoiceGrant, call_id, identity, capabilities)
                .await?;
        }
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        // A newer local authorization arrived while the RPC was in
        // flight. Do not settle the durable row for the obsolete value.
        Ok(if grant.is_current() {
            note_media_access(&self.calls, call_id, identity, capabilities.media_access());
            TeardownExecution::Executed
        } else {
            TeardownExecution::Occupied
        })
    }

    /// End a binding selected by the tenant's durable ending transaction.
    /// The caller must hold its admission fence across this RPC and commit.
    /// A successful DeleteRoom alone is not sufficient termination evidence.
    pub async fn force_end_bound_call(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
        binding_id: CallBindingId,
    ) -> Result<TeardownExecution, SfuError> {
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        let admin = self.admin();
        if admin.lookup_room(site, call_id).await?.is_some() {
            if !self.binding_matches(call_id, Some(binding_id)) {
                return Ok(TeardownExecution::StaleGeneration);
            }
            admin.delete_room(site, call_id).await?;
        }
        let absent = admin.lookup_room(site, call_id).await?.is_none();
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        Ok(if absent {
            TeardownExecution::Executed
        } else {
            TeardownExecution::Occupied
        })
    }

    /// Confirm provider absence for a binding whose caller independently
    /// proved durable room SID attribution. The admission transaction must
    /// hold the incarnation fence until the terminal state commits.
    pub async fn confirm_room_absent(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
        binding_id: CallBindingId,
    ) -> Result<bool, SfuError> {
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(false);
        }
        Ok(self.admin().lookup_room(site, call_id).await?.is_none()
            && self.binding_matches(call_id, Some(binding_id)))
    }

    /// A lost participant webhook may leave a durable binding without a
    /// room SID. Recover the SID only from a stable provider room containing
    /// a participant attributed to this exact binding's token. Neither a
    /// bare room name nor an old token's attributes prove the incarnation.
    pub async fn observe_bound_room(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
        binding_id: CallBindingId,
    ) -> Result<Option<RoomSid>, SfuError> {
        let snapshot = self.bound_room_snapshot(site, call_id, binding_id).await?;
        Ok(snapshot.and_then(|(sid, participants)| {
            participants
                .waddle
                .iter()
                .any(|participant| participant.binding_id == Some(binding_id))
                .then_some(sid)
        }))
    }

    /// Sample a provider room and its participants, excluding name reuse during
    /// the probe. The caller must establish the durable SID attribution (or
    /// authenticated binding attributes) and fence concurrent DB observations
    /// before accepting these facts as logical lifecycle transitions.
    pub async fn bound_room_snapshot(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
        binding_id: CallBindingId,
    ) -> Result<Option<(RoomSid, crate::RoomOccupancy)>, SfuError> {
        if !self.binding_matches(call_id, Some(binding_id)) {
            return Ok(None);
        }
        let admin = self.admin();
        let Some(sid) = admin
            .lookup_room(site, call_id)
            .await?
            .and_then(|room| room.sid)
        else {
            return Ok(None);
        };
        let participants = admin.room_occupancy(site, call_id).await?;
        let still_same_room = admin
            .lookup_room(site, call_id)
            .await?
            .and_then(|room| room.sid)
            .as_ref()
            == Some(&sid);
        Ok(
            (still_same_room && self.binding_matches(call_id, Some(binding_id)))
                .then_some((sid, participants)),
        )
    }

    fn admin(&self) -> Arc<dyn LiveKitAdmin> {
        Arc::clone(&credential_snapshot(&self.credentials).admin)
    }

    pub fn current_generation(&self, call_id: &CallId) -> Option<CallGeneration> {
        self.calls.get(call_id).map(|entry| entry.generation)
    }

    /// Provider occupancy for actor-only repair on an owner whose local SFU
    /// cache may be empty after restart. This never changes media authority.
    pub async fn live_room_occupancy(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
    ) -> Result<crate::RoomOccupancy, SfuError> {
        self.admin().room_occupancy(site, call_id).await
    }

    async fn remove_participant<F, Fut>(
        &self,
        site: AdminCallSite,
        intent: &CallTeardownIntentLite,
        identity: &Identity,
        participant_sid: Option<&ParticipantSid>,
        observe: Option<F>,
    ) -> Result<TeardownExecution, SfuError>
    where
        F: FnOnce(ObservedCallSids) -> Fut + Send,
        Fut: Future<Output = ()> + Send,
    {
        let call_id = &intent.call_id;
        let generation = intent.generation;
        let room_sid = intent.room_sid.as_ref();
        let entry_missing = self.calls.get(call_id).is_none();
        let mut provider_room_sid = None;
        // A participant-sid fence is locally decidable only when the
        // registry tracks this identity in this call. A missing entry
        // (restart / non-hosting replica) AND an existing entry that no
        // longer tracks the identity (partial registry, identity rejoined
        // elsewhere with a newer sid) both leave the fence unresolved —
        // resolve it against LiveKit's live occupancy instead of
        // discarding it (#1612 review rounds 8-9).
        let participant_fence_unresolved_locally = self
            .calls
            .get(call_id)
            .is_none_or(|entry| !entry.participants.contains_key(identity));
        match self.guard(
            call_id,
            generation,
            room_sid,
            Some((identity, participant_sid)),
            intent.occupant_session.is_some(),
        ) {
            TeardownGuard::Proceed => {}
            TeardownGuard::Stale => return Ok(TeardownExecution::StaleGeneration),
            TeardownGuard::Unresolved => return Ok(TeardownExecution::Occupied),
        }
        if let Some(fence) = participant_sid {
            if participant_fence_unresolved_locally {
                let occupancy = self.admin().room_occupancy(site, call_id).await?;
                match occupancy
                    .waddle
                    .iter()
                    .find(|participant| &participant.identity == identity)
                {
                    // Already gone: the removal this intent wanted has
                    // happened; success without touching the room.
                    None => return Ok(TeardownExecution::Executed),
                    Some(LiveParticipant {
                        participant_sid: Some(live),
                        ..
                    }) if live != fence => return Ok(TeardownExecution::StaleGeneration),
                    Some(LiveParticipant {
                        participant_sid: Some(_),
                        ..
                    }) => {}
                    // A live identity without its SID cannot prove the
                    // captured fence still names this incarnation.
                    Some(LiveParticipant {
                        participant_sid: None,
                        ..
                    }) => return Ok(TeardownExecution::Occupied),
                }
            }
        } else if entry_missing {
            if let Some(fence) = room_sid {
                if let Some(live) = self.live_room_sid(site, call_id).await? {
                    if &live != fence {
                        return Ok(TeardownExecution::StaleGeneration);
                    }
                    provider_room_sid = Some(live);
                }
            }
        }
        let probe_started = Utc::now();
        let mut evidence = ObservedCallSids::none();
        if intent.binding_id.is_some() {
            let occupancy = self.admin().room_occupancy(site, call_id).await?;
            let mut matching = occupancy
                .waddle
                .iter()
                .filter(|live| &live.identity == identity);
            match matching.next() {
                None => return Ok(TeardownExecution::Executed),
                Some(live) if live.binding_id != intent.binding_id => {
                    return Ok(TeardownExecution::StaleGeneration)
                }
                Some(live)
                    if participant_sid.is_some_and(|expected| {
                        live.participant_sid.as_ref() != Some(expected)
                    }) =>
                {
                    return Ok(TeardownExecution::StaleGeneration)
                }
                Some(live) => {
                    // The existing provider check is also the observation
                    // boundary. No additional query is necessary, and
                    // ambiguous/missing audit evidence cannot gate removal.
                    evidence = ObservedCallSids {
                        binding_id: live.binding_id,
                        room_sid: provider_room_sid,
                        participant_sid: live.participant_sid.clone(),
                        media_generation: live.media_generation,
                        observed_event_at: None,
                    };
                    if matching.next().is_some() {
                        evidence.participant_sid = None;
                    }
                }
            }
        }
        if let Some(outcome) = self.final_participant_guard(intent, identity, entry_missing) {
            return Ok(outcome);
        }
        if let Some(observe) = observe {
            let sampled_sid = evidence.participant_sid.clone();
            observe(evidence).await;
            // The optional bookkeeping callback can take time. Recheck the
            // same local fences before the provider RPC, never add network
            // evidence reads or fail enforcement for missing audit proof.
            match self.guard(
                call_id,
                generation,
                room_sid,
                Some((identity, participant_sid)),
                intent.occupant_session.is_some(),
            ) {
                TeardownGuard::Proceed => {}
                TeardownGuard::Stale => return Ok(TeardownExecution::StaleGeneration),
                TeardownGuard::Unresolved => return Ok(TeardownExecution::Occupied),
            }
            if let Some(outcome) =
                self.final_participant_guard(intent, identity, self.calls.get(call_id).is_none())
            {
                return Ok(outcome);
            }
            if sampled_sid.as_ref().is_some_and(|sid| {
                self.participant_changed_since(call_id, identity, sid, probe_started)
            }) {
                // A conclusive newer local SID invalidates this sampled
                // action. For an identity-only intent re-authorize on retry.
                return Ok(if participant_sid.is_none() {
                    TeardownExecution::Occupied
                } else {
                    TeardownExecution::StaleGeneration
                });
            }
        }
        self.admin()
            .remove_participant(site, call_id, identity)
            .await?;
        Ok(TeardownExecution::Executed)
    }

    fn final_participant_guard(
        &self,
        intent: &CallTeardownIntentLite,
        identity: &Identity,
        entry_missing: bool,
    ) -> Option<TeardownExecution> {
        let call_id = &intent.call_id;
        // #1608: a session-bearing removal must not eject a
        // registration rebound to a NEWER session. Checked HERE — after
        // every await above (guard resolution, occupancy probes) — so
        // only the identity-keyed admin request itself remains outside
        // the check; that residue is irreducible for a remote effect
        // and converges via the participant_joined re-assertion and
        // reconciliation paths. A registration with no binding — or
        // none at all — proves nothing and does not block.
        if let Some(intent_session) = intent.session.as_ref() {
            let rebound = self.calls.get(call_id).is_some_and(|entry| {
                entry.participants.get(identity).is_some_and(|state| {
                    state
                        .session
                        .as_ref()
                        .is_some_and(|bound| bound != intent_session)
                })
            });
            if rebound {
                return Some(TeardownExecution::StaleGeneration);
            }
        }
        // Unlike the sid check above this one FAILS CLOSED on an unbound
        // registration: a durable occupant intent is old by construction
        // (minted at the departure, executed after a retry or a restart),
        // so a registration restored without a generation in the meantime
        // may be the same user's live replacement whose media never dropped.
        // Only an entry bound to EXACTLY the intent's generation — or no
        // entry at all — lets the admin removal proceed; restored
        // registrations converge through the reconcile backstop.
        if let Some(intent_occupant_session) = intent.occupant_session.as_ref() {
            // `Some(Some(_))` bound, `Some(None)` unbound, `None` the call is
            // tracked but this identity is not.
            let tracked = self.calls.get(call_id).and_then(|entry| {
                entry
                    .participants
                    .get(identity)
                    .map(|state| state.occupant_session)
            });
            match tracked {
                Some(Some(bound)) if bound == *intent_occupant_session => {}
                // Restored without a generation: only an intent minted by a
                // CONFIRMED departure may remove it (#1703).
                Some(None) if intent.unbound_occupant == UnboundOccupantPolicy::TearDown => {}
                Some(_) => return Some(TeardownExecution::StaleGeneration),
                // A PARTIAL entry (another participant restored by a webhook
                // while this identity's live replacement is known only to
                // LiveKit) is as undecidable as a missing one: defer until
                // the reconcile pass has merged the live identities
                // (`merge_live_identities`), which then either binds nothing
                // (removal proceeds) or restores an unbound entry (refused).
                None if !entry_missing
                    && !self.reconcile_pass_completed.load(Ordering::Acquire)
                    && !self.allow_missing_entry_before_reconcile =>
                {
                    return Some(TeardownExecution::Occupied);
                }
                None => {}
            }
        }
        if !self.binding_matches(call_id, intent.binding_id) {
            return Some(TeardownExecution::StaleGeneration);
        }
        None
    }

    fn participant_changed_since(
        &self,
        call_id: &CallId,
        identity: &Identity,
        sid: &ParticipantSid,
        probe_started: DateTime<Utc>,
    ) -> bool {
        self.calls.get(call_id).is_some_and(|entry| {
            entry.participants.get(identity).is_some_and(|state| {
                state
                    .participant_sid_observed_at
                    .is_some_and(|at| at > probe_started)
                    && state
                        .participant_sid
                        .as_ref()
                        .is_some_and(|live| live != sid)
            })
        })
    }

    /// Resolve the exact media incarnation using provider evidence. Local
    /// membership may still name a different SID after a missed webhook.
    async fn remove_exact_participant<F, Fut>(
        &self,
        site: AdminCallSite,
        intent: &CallTeardownIntentLite,
        identity: &Identity,
        participant_sid: Option<&ParticipantSid>,
        observe: Option<F>,
    ) -> Result<TeardownExecution, SfuError>
    where
        F: FnOnce(ObservedCallSids) -> Fut + Send,
        Fut: Future<Output = ()> + Send,
    {
        let finish = |execution, reason: &'static str| {
            tracing::info!(
                site = site.subject(), call_id = %intent.call_id,
                identity = %identity.as_livekit_identity(),
                expected_generation = ?intent.occupant_session, expected_sid = ?participant_sid,
                outcome = ?execution, reason, "exact media removal decision"
            );
            Ok(execution)
        };
        if participant_sid.is_none() && intent.occupant_session.is_none() {
            return finish(TeardownExecution::Occupied, "missing_target_evidence");
        }
        let mut provider_room_sid = None;
        if let Some(expected) = intent.room_sid.as_ref() {
            match self.live_room_sid(site, &intent.call_id).await? {
                None => return finish(TeardownExecution::Executed, "room_absent"),
                Some(live) if &live != expected => {
                    return finish(TeardownExecution::StaleGeneration, "room_changed")
                }
                Some(live) => provider_room_sid = Some(live),
            }
        }
        let probe_started = Utc::now();
        let occupancy = self.admin().room_occupancy(site, &intent.call_id).await?;
        let mut matching = occupancy
            .waddle
            .iter()
            .filter(|live| &live.identity == identity);
        let Some(live) = matching.next() else {
            return finish(TeardownExecution::Executed, "participant_absent");
        };
        if matching.next().is_some() {
            return finish(TeardownExecution::Occupied, "participant_ambiguous");
        }
        if intent.binding_id.is_some() && live.binding_id.is_none() {
            return finish(TeardownExecution::Occupied, "binding_unattributed");
        }
        // An observed revocation names a specific participant in a proved
        // room. The SID below must still match before removal.
        let exact_revocation = intent.room_sid.is_some()
            && matches!(
                intent.target,
                TeardownTargetLite::RemovedParticipant {
                    cause: ParticipantRemovalCause::ObservedRevokedCredential,
                    participant_sid: Some(_),
                    ..
                }
            );
        if live.binding_id != intent.binding_id && !exact_revocation {
            return finish(
                TeardownExecution::StaleGeneration,
                "binding_unattributed_or_changed",
            );
        }
        if intent.occupant_session.is_some() && live.media_generation != intent.occupant_session {
            // Unknown legacy media is deliberately outside the attributed
            // takeover contract. A missing tag never proves old authority.
            if live.media_generation.is_none() {
                tracing::warn!(site = site.subject(), call_id = %intent.call_id,
                    identity = %identity.as_livekit_identity(), expected_generation = ?intent.occupant_session,
                    "provider did not echo generation attribute; retrying attributed media retirement");
                return finish(TeardownExecution::Occupied, "generation_unattributed");
            }
            return finish(
                TeardownExecution::StaleGeneration,
                "generation_unattributed_or_changed",
            );
        }
        let Some(live_sid) = live.participant_sid.as_ref() else {
            return finish(TeardownExecution::Occupied, "participant_sid_unavailable");
        };
        if participant_sid.is_some_and(|expected| expected != live_sid)
            || self.participant_changed_since(&intent.call_id, identity, live_sid, probe_started)
        {
            return finish(
                TeardownExecution::StaleGeneration,
                "participant_sid_changed",
            );
        }
        // LiveKit cannot atomically compare this SID with identity-keyed removal.
        // A successor connecting during this last request remains a provider race.
        if !self.binding_matches(&intent.call_id, intent.binding_id) {
            return finish(TeardownExecution::StaleGeneration, "binding_changed");
        }
        if let Some(observe) = observe {
            observe(ObservedCallSids {
                binding_id: live.binding_id,
                room_sid: provider_room_sid,
                participant_sid: Some(live_sid.clone()),
                media_generation: live.media_generation,
                observed_event_at: None,
            })
            .await;
            if !self.binding_matches(&intent.call_id, intent.binding_id) {
                return finish(TeardownExecution::StaleGeneration, "binding_changed");
            }
            if self.participant_changed_since(&intent.call_id, identity, live_sid, probe_started) {
                return finish(
                    if participant_sid.is_none() {
                        TeardownExecution::Occupied
                    } else {
                        TeardownExecution::StaleGeneration
                    },
                    "participant_sid_changed",
                );
            }
        }
        self.admin()
            .remove_participant(site, &intent.call_id, identity)
            .await?;
        finish(TeardownExecution::Executed, "removed")
    }

    /// LiveKit's current sid for this room name, if the room exists.
    async fn live_room_sid(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
    ) -> Result<Option<RoomSid>, SfuError> {
        Ok(self
            .admin()
            .lookup_room(site, call_id)
            .await?
            .and_then(|room| room.sid))
    }

    pub async fn delete_room_if_empty(
        &self,
        call_id: &CallId,
        departing: Option<&Identity>,
        binding_id: Option<CallBindingId>,
        generation: Option<CallGeneration>,
        room_sid: Option<&RoomSid>,
    ) -> Result<TeardownExecution, SfuError> {
        let site = AdminCallSite::DepartureTeardown;
        if !self.binding_matches(call_id, binding_id) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        let entry_missing = self.calls.get(call_id).is_none();
        match self.guard(call_id, generation, room_sid, None, false) {
            TeardownGuard::Proceed => {}
            TeardownGuard::Stale => return Ok(TeardownExecution::StaleGeneration),
            TeardownGuard::Unresolved => return Ok(TeardownExecution::Occupied),
        }
        // Same missing-entry rule as `remove_participant`: a sid fence
        // that cannot be decided locally is resolved against LiveKit
        // before the destructive delete — an empty NEWER room (its
        // joiners still connecting) must not be deleted by a stale
        // intent from the previous incarnation (#1612 review).
        if entry_missing {
            if let Some(fence) = room_sid {
                if let Some(live) = self.live_room_sid(site, call_id).await? {
                    if &live != fence {
                        return Ok(TeardownExecution::StaleGeneration);
                    }
                }
            }
        }
        if self.calls.get(call_id).is_some() {
            return Ok(TeardownExecution::Occupied);
        }
        let occupancy = self.admin().room_occupancy(site, call_id).await?;
        let empty = match departing {
            Some(departing) => occupancy.is_empty_except(departing),
            None => occupancy.foreign == 0 && occupancy.waddle.is_empty(),
        };
        if !empty || self.calls.get(call_id).is_some() {
            return Ok(TeardownExecution::Occupied);
        }
        if !self.binding_matches(call_id, binding_id) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        self.admin().delete_room(site, call_id).await?;
        Ok(TeardownExecution::Executed)
    }

    /// Execute a durable intent. Room intents use strict emptiness because
    /// they intentionally carry no participant identity; the inline path
    /// calls [`Self::delete_room_if_empty`] with its departing identity so a
    /// just-removed participant echoed by LiveKit does not block cleanup.
    pub async fn execute(
        &self,
        intent: &CallTeardownIntentLite,
    ) -> Result<TeardownExecution, SfuError> {
        self.execute_inner::<_, std::future::Ready<()>>(
            intent,
            None::<fn(ObservedCallSids) -> std::future::Ready<()>>,
        )
        .await
    }

    /// Invoke optional bookkeeping from the already-required provider
    /// evidence, immediately before a participant removal. The observer
    /// cannot veto provider enforcement; callers may bound or skip it.
    pub async fn execute_with_removal_observer<F, Fut>(
        &self,
        intent: &CallTeardownIntentLite,
        observe: F,
    ) -> Result<TeardownExecution, SfuError>
    where
        F: FnOnce(ObservedCallSids) -> Fut + Send,
        Fut: Future<Output = ()> + Send,
    {
        self.execute_inner(intent, Some(observe)).await
    }

    async fn execute_inner<F, Fut>(
        &self,
        intent: &CallTeardownIntentLite,
        observe: Option<F>,
    ) -> Result<TeardownExecution, SfuError>
    where
        F: FnOnce(ObservedCallSids) -> Fut + Send,
        Fut: Future<Output = ()> + Send,
    {
        if !self.binding_matches(&intent.call_id, intent.binding_id) {
            return Ok(TeardownExecution::StaleGeneration);
        }
        let site = AdminCallSite::for_teardown(&intent.target);
        match &intent.target {
            TeardownTargetLite::DisplacedParticipant {
                identity,
                participant_sid,
            } => {
                self.remove_exact_participant(
                    site,
                    intent,
                    identity,
                    participant_sid.as_ref(),
                    observe,
                )
                .await
            }
            TeardownTargetLite::RemovedParticipant {
                identity,
                participant_sid: Some(participant_sid),
                cause: ParticipantRemovalCause::ObservedRevokedCredential,
            } if intent.binding_id.is_some() => {
                self.remove_exact_participant(
                    site,
                    intent,
                    identity,
                    Some(participant_sid),
                    observe,
                )
                .await
            }
            TeardownTargetLite::RemovedParticipant {
                cause: ParticipantRemovalCause::ObservedRevokedCredential,
                ..
            } => Ok(TeardownExecution::StaleGeneration),
            TeardownTargetLite::Participant {
                identity,
                participant_sid,
            }
            | TeardownTargetLite::RemovedParticipant {
                identity,
                participant_sid,
                ..
            } => {
                self.remove_participant(site, intent, identity, participant_sid.as_ref(), observe)
                    .await
            }
            TeardownTargetLite::Room => {
                self.delete_room_if_empty(
                    &intent.call_id,
                    None,
                    intent.binding_id,
                    intent.generation,
                    intent.room_sid.as_ref(),
                )
                .await
            }
        }
    }

    fn guard(
        &self,
        call_id: &CallId,
        generation: Option<CallGeneration>,
        room_sid: Option<&RoomSid>,
        participant: Option<(&Identity, Option<&ParticipantSid>)>,
        occupant_fence: bool,
    ) -> TeardownGuard {
        let Some(entry) = self.calls.get(call_id) else {
            // An occupant-generation fence (#1703) is as undecidable without
            // a local entry as the sid fences: the intent waits for the
            // reconcile pass to restore the registry (a same-FullJID
            // replacement that re-registered in the meantime then fails the
            // occupant comparison) instead of ejecting by identity.
            let carries_fence = generation.is_some()
                || room_sid.is_some()
                || participant.is_some_and(|(_, participant_sid)| participant_sid.is_some())
                || occupant_fence;
            if carries_fence
                && !self.allow_missing_entry_before_reconcile
                && !self.reconcile_pass_completed.load(Ordering::Acquire)
            {
                return TeardownGuard::Unresolved;
            }
            return TeardownGuard::Proceed;
        };
        if generation.is_some_and(|generation| entry.generation > generation) {
            return TeardownGuard::Stale;
        }
        if let Some(observed) = room_sid {
            match entry.room_sid.as_ref() {
                Some(live) if live != observed => return TeardownGuard::Stale,
                Some(_) => {}
                None => return TeardownGuard::Unresolved,
            }
        }
        if let Some((identity, Some(observed))) = participant {
            if let Some(state) = entry.participants.get(identity) {
                match state.participant_sid.as_ref() {
                    Some(live) if live != observed => return TeardownGuard::Stale,
                    Some(_) => {}
                    None => return TeardownGuard::Unresolved,
                }
            }
        }
        TeardownGuard::Proceed
    }
}

/// Handles share the live registry and its fences. A pending teardown holds a
/// handle only until persistence completes, without retaining a router guard.
#[derive(Clone)]
pub struct LiveKitSfu {
    companions: Arc<crate::CompanionProbes>,
    tenant_scope: Option<CallTenantScope>,
    /// A rotation never changes the immutable media endpoint.
    ws_url: WebsocketUrl,
    credentials: SfuCredentialSlot,
    calls: CallRegistry,
    bindings: CallBindings,
    // Synchronizes projection changes with asynchronous observation publication.
    binding_changes: Arc<Mutex<()>>,
    call_generations: Arc<DashMap<CallId, GenerationEntry>>,
    /// Live JWT identifiers per `(call, identity)`, each carrying
    /// its `exp` so revocation entries can be swept once the token
    /// would have lapsed anyway. Capped at
    /// [`MAX_ISSUED_PER_PARTICIPANT`] entries per key — the oldest
    /// is revoked and evicted FIFO at the cap. Its revocation remains until
    /// expiry, so trimming active history never forgets a valid credential.
    issued: IssuedTokens,
    /// Wall-clock instant each `(call, identity)` was last registered.
    /// Read only by the reconciliation backstop to enforce
    /// [`RECONCILE_GRACE_SECONDS`]: a participant absent from LiveKit's
    /// `ListParticipants` is only swept once it has been registered
    /// longer than the grace window, so a still-connecting joiner is
    /// never mistaken for a ghost. This is deliberately refreshed on
    /// every sighting/re-registration; durable teardown supersession
    /// instead reads `ParticipantState::first_registered_at`, which
    /// advances only on absent->present transitions. Kept in lockstep
    /// with `calls`: written in `register_call_participant`, removed
    /// in `clear_local_state`.
    registered_at: Arc<DashMap<(CallId, Identity), DateTime<Utc>>>,
    /// Wall-clock instant the SFU last minted a join token for the
    /// current `(call, identity)` registration. Used by higher layers
    /// that need to distinguish a locally-minted rejoin from a
    /// participant that was merely observed after reconnecting through
    /// another node or an older still-valid token.
    last_minted_at: Arc<DashMap<(CallId, Identity), DateTime<Utc>>>,
    /// Consecutive reconciliation passes each `(call, identity)` has
    /// been observed absent from LiveKit's `ListParticipants` (#1127).
    /// A participant is only swept once the streak reaches
    /// [`RECONCILE_ABSENT_PASSES`]; the streak resets when the
    /// participant is observed connected, when the pass for its call
    /// fails (absence unconfirmed), and on (re-)registration. Entries
    /// are removed in `clear_local_state` so the map cannot outgrow
    /// the registry.
    absent_streak: Arc<DashMap<(CallId, Identity), u32>>,
    /// Map of revoked JWT identifiers to the `exp` of the token they
    /// belonged to. Entries are swept lazily once `Utc::now() > exp`:
    /// a revoked token past its expiry cannot be replayed regardless
    /// of whether the SFU still remembers its jti, so keeping it in
    /// the map after that point is pure overhead. LiveKit still does
    /// not consult this map on join, so every revocation path that
    /// should actively eject a live holder must ALSO schedule a
    /// guarded admin-side convergence (`RemoveParticipant` for
    /// revoke-to-nothing, `UpdateParticipant` for downgrades).
    revoked: RevokedTokens,
    /// Bound revocations match exact signed hashes until binding end.
    /// Legacy unbound revocations expire or clear on authorized issuance.
    pending_revocation_ejects: Arc<PendingEjections>,
    revocation_reporter: Arc<RevocationReporter>,
    /// Latest media grants that SHOULD be in effect per
    /// `(call, identity)`, written before a push task is spawned and
    /// consumed by whichever task wins that key's lock. Last writer
    /// wins, so a superseded push never reaches LiveKit.
    desired_grants: DesiredGrants,
    /// Per-`(call, identity)` lock serializing grant pushes, so two
    /// concurrent `UpdateParticipant` requests for one participant
    /// cannot race on HTTP timing (see
    /// [`Self::schedule_permission_update`]). Entries are reaped by the
    /// last task to release them ([`reap_grant_lock`]) — deliberately
    /// NOT in `clear_local_state`, so a key's serialization survives an
    /// unregister/rejoin while a push is still in flight.
    grant_locks: GrantLocks,
    /// Captured at construction time. Remote evict happens as a
    /// `tokio::spawn` here so the synchronous `SfuService` surface
    /// can stay sync and the IQ-result on session-terminate never
    /// blocks on the SFU's admin endpoint. `None` when the SFU was
    /// constructed outside a Tokio runtime (only the local-bookkeeping
    /// unit tests do this) — in that case the remote leg is a no-op,
    /// matching pre-LK-admin behaviour for those tests.
    runtime: Option<Handle>,
    /// Bounds the number of concurrent admin REST calls in flight so
    /// a teardown burst can't fan out into thousands of reqwest tasks
    /// — see [`ADMIN_CONCURRENCY`] for the cap.
    admin_permits: Arc<Semaphore>,
    teardown_reporter: TeardownReporter,
    reconcile_pass_completed: Arc<AtomicBool>,
}

impl std::fmt::Debug for LiveKitSfu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let credentials = credential_snapshot(&self.credentials);
        f.debug_struct("LiveKitSfu")
            .field("config", &credentials.config)
            .field("calls_len", &self.calls.len())
            .field("issued_len", &self.issued.len())
            .field("revoked_len", &self.revoked.len())
            .field("runtime_attached", &self.runtime.is_some())
            .finish()
    }
}

impl LiveKitSfu {
    /// The client-facing websocket URL of this SFU: the provider's endpoint.
    pub fn ws_url(&self) -> &WebsocketUrl {
        &self.ws_url
    }

    /// The TURN host this SFU's clients relay through.
    pub fn turn_host(&self) -> TurnHost {
        credential_snapshot(&self.credentials)
            .config
            .turn_host
            .clone()
    }

    /// The secret LiveKit signs this SFU's webhook deliveries with.
    pub fn webhook_secret(&self) -> ApiSecret {
        credential_snapshot(&self.credentials)
            .config
            .webhook_secret
            .clone()
    }

    fn binding_id(&self, call_id: &CallId) -> Option<CallBindingId> {
        self.bindings.get(call_id).map(|binding| *binding)
    }

    /// Local state from an ended incarnation cannot authorize operations on
    /// a reused room name. Keep generation tombstones and revoked JTIs; remove
    /// registration, outstanding mint, and pending capability evidence.
    fn clear_incarnation_state(&self, call_id: &CallId) {
        if let Some((_, entry)) = self.calls.remove(call_id) {
            self.mark_call_cleared(call_id, entry.generation, Utc::now());
        }
        let keys: Vec<_> = self
            .issued
            .iter()
            .filter(|entry| &entry.key().0 == call_id)
            .map(|entry| entry.key().clone())
            .collect();
        for key in keys {
            if let Some((_, tokens)) = self.issued.remove(&key) {
                for token in tokens {
                    self.revoked.insert(token.jti, token.exp);
                }
            }
        }
        self.registered_at.retain(|key, _| &key.0 != call_id);
        self.last_minted_at.retain(|key, _| &key.0 != call_id);
        self.absent_streak.retain(|key, _| &key.0 != call_id);
        self.pending_revocation_ejects
            .retain(|key, _| &key.0 != call_id);
        self.desired_grants.retain(|key, _| &key.0 != call_id);
    }

    fn admin(&self) -> Arc<dyn LiveKitAdmin> {
        Arc::clone(&credential_snapshot(&self.credentials).admin)
    }

    pub(crate) async fn room_publications(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
    ) -> Result<Vec<ParticipantPublications>, SfuError> {
        self.admin().room_publications(site, call_id).await
    }

    pub(crate) async fn mute_published_track(
        &self,
        site: AdminCallSite,
        call_id: &CallId,
        identity: &Identity,
        track_sid: &TrackSid,
    ) -> Result<TrackMuteOutcome, SfuError> {
        self.admin()
            .mute_published_track(site, call_id, identity, track_sid)
            .await
    }

    pub(crate) fn caption_probe_admin(&self) -> Option<Arc<dyn CaptionProbeAdmin>> {
        credential_snapshot(&self.credentials)
            .caption_probe_admin
            .clone()
    }

    fn next_call_generation(&self, call_id: &CallId, floor: u64) -> CallGeneration {
        self.call_generations
            .entry(call_id.clone())
            .or_insert_with(|| GenerationEntry::new(floor))
            .next_generation(floor)
    }

    fn mark_call_cleared(
        &self,
        call_id: &CallId,
        generation: CallGeneration,
        cleared_at: DateTime<Utc>,
    ) {
        self.call_generations
            .entry(call_id.clone())
            .or_insert_with(|| GenerationEntry::new(generation.as_u64()))
            .mark_cleared(generation, cleared_at);
    }

    fn prune_generation_tombstones(&self, now: DateTime<Utc>) {
        let cutoff = now - ChronoDuration::hours(GENERATION_TOMBSTONE_TTL_HOURS);
        // Never touch `calls` while holding a `call_generations` shard:
        // registration/adoption/rotation hold a `calls` guard and then
        // enter `next_call_generation` (which locks `call_generations`),
        // so nesting the maps here in the opposite order is an AB/BA
        // deadlock (#1612 review round 9). Snapshot candidates first,
        // consult `calls` lock-free of `call_generations`, and let
        // `remove_if` re-verify expiry under the shard lock.
        let expired: Vec<CallId> = self
            .call_generations
            .iter()
            .filter(|entry| entry.value().tombstone_expired(cutoff))
            .map(|entry| entry.key().clone())
            .collect();
        for call_id in expired {
            if self.calls.contains_key(&call_id) {
                continue;
            }
            self.call_generations
                .remove_if(&call_id, |_, entry| entry.tombstone_expired(cutoff));
        }
    }

    fn rotate_room_incarnation_from_listing(
        &self,
        call_id: &CallId,
        listed_room_sid: &RoomSid,
        listing_started_at: DateTime<Utc>,
    ) {
        let Some(mut entry) = self.calls.get_mut(call_id) else {
            return;
        };
        let Some(current_room_sid) = entry.room_sid.as_ref() else {
            // A sid-less entry created after this listing was requested
            // is a fresh same-name rejoin; the listing may be a snapshot
            // of the previous (already-cleared) incarnation, and stamping
            // its sid here would let that incarnation's delayed leave
            // webhooks pass the fence against the new registration.
            if entry.created_at > listing_started_at {
                tracing::info!(
                    call_id = %call_id,
                    listed_room_sid = %listed_room_sid,
                    "SFU reconcile: not learning a listing sid onto an entry created after the listing request"
                );
                return;
            }
            entry.room_sid = Some(listed_room_sid.clone());
            entry.room_sid_observed_at = Some(listing_started_at);
            return;
        };
        if current_room_sid == listed_room_sid {
            return;
        }
        // The stored sid was observed AFTER this listing was requested:
        // the listing is the stale snapshot (an old incarnation listed
        // just before a webhook restored the newer room). Rotating here
        // would roll the fence back and let a delayed `room_finished`
        // for the old room clear the current call.
        if entry
            .room_sid_observed_at
            .is_some_and(|observed_at| observed_at > listing_started_at)
        {
            tracing::info!(
                call_id = %call_id,
                listed_room_sid = %listed_room_sid,
                stored_room_sid = %current_room_sid,
                "SFU reconcile: ignoring stale room listing older than the stored sid observation"
            );
            return;
        }
        let next_generation = self.next_call_generation(call_id, entry.generation.as_u64());
        tracing::info!(
            call_id = %call_id,
            old_room_sid = %current_room_sid,
            new_room_sid = %listed_room_sid,
            old_generation = %entry.generation,
            new_generation = %next_generation,
            "SFU reconcile: LiveKit room sid rotated; reincarnating the local call entry"
        );
        entry.generation = next_generation;
        entry.room_sid = Some(listed_room_sid.clone());
        entry.room_sid_observed_at = Some(listing_started_at);
        for participant in entry.participants.values_mut() {
            participant.participant_sid = None;
            participant.advance_registration_revision();
        }
    }

    fn adopt_discovered_call(
        &self,
        call_id: &CallId,
        room_sid: Option<RoomSid>,
        participants: &[LiveParticipant],
        now: DateTime<Utc>,
    ) -> bool {
        if participants.is_empty() {
            return false;
        }
        let dashmap::Entry::Vacant(entry) = self.calls.entry(call_id.clone()) else {
            return false;
        };
        let generation = self.next_call_generation(call_id, 0);
        let participant_states: HashMap<Identity, ParticipantState> = participants
            .iter()
            .cloned()
            .map(|participant| {
                let mut state = ParticipantState::restored(
                    now,
                    participant.participant_sid,
                    participant.media_generation,
                );
                if let Some(media_access) = participant.media_access {
                    state.note_media_access(media_access, now);
                }
                (participant.identity, state)
            })
            .collect();
        entry.insert(CallEntry {
            binding_id: self.binding_id(call_id),
            generation,
            created_at: now,
            room_sid_observed_at: room_sid.as_ref().map(|_| now),
            room_sid,
            participants: participant_states,
        });
        for participant in participants {
            let identity = &participant.identity;
            self.registered_at
                .insert((call_id.clone(), identity.clone()), now);
            self.absent_streak
                .remove(&(call_id.clone(), identity.clone()));
            self.schedule_observed_revocation_eject(call_id, participant);
        }
        true
    }

    /// Merge LiveKit-reported live identities into an EXISTING call
    /// entry that is missing them — the partial-restart case where one
    /// participant was re-registered by a webhook before the reconcile
    /// pass ran, so the vacant-entry adoption path never fires and the
    /// remaining connected identities would otherwise stay invisible
    /// (unknown-session terminates, missed survivor sweeps). Merged
    /// identities are restored (no mint) and stamped `now`, exactly
    /// like adoption. Returns how many were merged (#1449 codex
    /// round 3).
    fn merge_live_identities(
        &self,
        call_id: &CallId,
        live: &[LiveParticipant],
        now: DateTime<Utc>,
        probe_freshness_boundary: DateTime<Utc>,
    ) -> usize {
        let mut merged = 0;
        {
            let Some(mut entry) = self.calls.get_mut(call_id) else {
                return 0;
            };
            for live_participant in live {
                let identity = &live_participant.identity;
                let participant_sid = &live_participant.participant_sid;
                if let Some(participant) = entry.participants.get_mut(identity) {
                    if matches!((participant.occupant_session, live_participant.media_generation),
                        (Some(current), Some(observed)) if current != observed)
                    {
                        continue;
                    }
                    if participant_sid.is_some()
                        && participant.participant_sid.is_none()
                        // First-SID learning is freshness-gated too
                        // (#1612 review round 11): a sid-less state
                        // REGISTERED AFTER the probe went out is a fresh
                        // incarnation, and the probe's sid belongs to
                        // the previous one — learning it would let a
                        // delayed old `participant_left` match the fence
                        // and clear the replacement.
                        && participant.first_registered_at <= probe_freshness_boundary
                    {
                        participant.participant_sid.clone_from(participant_sid);
                        participant.media_generation = live_participant.media_generation;
                        participant.advance_registration_revision();
                        participant.participant_sid_observed_at = Some(now);
                        participant.participant_sid_contested_at = None;
                    } else if participant_sid.is_some()
                        // Only a stored sid may be ADVANCED here; a sid-less
                        // state is exclusively the first-fill branch above,
                        // whose registration-time gate must not be bypassed
                        // via `None != Some`.
                        && participant.participant_sid.is_some()
                        && participant.participant_sid.as_ref() != participant_sid.as_ref()
                        && participant
                            .participant_sid_observed_at
                            .is_none_or(|observed_at| observed_at < probe_freshness_boundary)
                    {
                        // The authoritative occupancy reports a DIFFERENT
                        // sid than the fence we hold, and no webhook
                        // observation newer than this pass contradicts it:
                        // the participant reconnected within the same room
                        // incarnation and the join delivery was lost. Keep
                        // the fence current so a delayed old leave or
                        // teardown job cannot match the stale sid and
                        // clear the live participant (#1612 review
                        // round 9).
                        tracing::info!(
                            call_id = %call_id,
                            identity = %identity.as_livekit_identity(),
                            "SFU reconcile: advancing a stale participant sid from authoritative occupancy"
                        );
                        participant.participant_sid.clone_from(participant_sid);
                        participant.media_generation = live_participant.media_generation;
                        participant.advance_registration_revision();
                        participant.participant_sid_observed_at = Some(now);
                        participant.participant_sid_contested_at = None;
                    } else if participant_sid.is_some()
                        && participant.participant_sid.as_ref() == participant_sid.as_ref()
                        && participant
                            .participant_sid_contested_at
                            .is_some_and(|contested_at| contested_at < probe_freshness_boundary)
                    {
                        // The authoritative occupancy CONFIRMS the
                        // stored fence, and the probe went out after
                        // the ambiguity arose, so the contest is
                        // resolved in the stored sid's favor. A probe
                        // predating the contest proves nothing about
                        // which same-second twin survived (#1612
                        // review round 14).
                        participant.participant_sid_contested_at = None;
                        participant.advance_registration_revision();
                    }
                    // A generation describes its SID, not the identity alone.
                    // Fill missing evidence only for that same SID and a probe
                    // no older than the retained observation. A stale probe
                    // rejected above cannot overwrite a newer generation.
                    if participant_sid.is_some()
                        && participant.participant_sid.as_ref() == participant_sid.as_ref()
                        && participant.media_generation.is_none()
                        && live_participant.media_generation.is_some()
                        && participant
                            .participant_sid_observed_at
                            .is_none_or(|at| at <= probe_freshness_boundary)
                    {
                        participant.media_generation = live_participant.media_generation;
                        participant.advance_registration_revision();
                    }
                    // The roster's permission describes its own SID. Take it
                    // for that connection only, and never over a grant this
                    // process minted or pushed after the probe went out.
                    if let Some(media_access) = live_participant.media_access {
                        if participant_sid.is_some()
                            && participant.participant_sid.as_ref() == participant_sid.as_ref()
                            && participant
                                .media_access_observed_at
                                .is_none_or(|at| at <= probe_freshness_boundary)
                        {
                            participant.note_media_access(media_access, now);
                        }
                    }
                } else {
                    let mut restored = ParticipantState::restored(
                        now,
                        participant_sid.clone(),
                        live_participant.media_generation,
                    );
                    if let Some(media_access) = live_participant.media_access {
                        restored.note_media_access(media_access, now);
                    }
                    entry.participants.insert(identity.clone(), restored);
                    merged += 1;
                }
            }
        }
        // Re-arm pending revocation ejects for EVERY reconciled live
        // identity, not only newly inserted ones (#1612 review round
        // 14): when the pre-connect admin removal completed as
        // not-found and the join webhook was lost, reconciliation only
        // fills or advances the ALREADY-TRACKED identity's sid — the
        // merged-count gate would skip the eject backstop and leave
        // the revoked holder connected.
        for participant in live {
            let identity = &participant.identity;
            let key = (call_id.clone(), identity.clone());
            self.registered_at.entry(key.clone()).or_insert(now);
            self.absent_streak.remove(&key);
            self.schedule_observed_revocation_eject(call_id, participant);
        }
        merged
    }

    /// Build a [`LiveKitSfu`] backed by the production reqwest admin
    /// client. Captures the current Tokio runtime handle if one is
    /// active so the teardown hot path can fire `RemoveParticipant` +
    /// `DeleteRoom` admin calls without making the [`SfuService`]
    /// surface async.
    pub fn try_new(config: SfuConfig) -> Result<Self, SfuError> {
        let admin_base = admin_base_url_from_ws(&config.ws_url)?;
        let admin = ReqwestLiveKitAdmin::try_new(
            admin_base,
            config.api_key.clone(),
            config.api_secret.clone(),
        )?;
        let admin = Arc::new(admin);
        Ok(Self::with_admins(config, admin.clone(), Some(admin)))
    }

    /// Build the production admin client with a typed failure observer.
    pub fn new_with_observer(
        config: SfuConfig,
        observer: Arc<dyn AdminCallObserver>,
    ) -> Result<Self, SfuError> {
        let admin_base = admin_base_url_from_ws(&config.ws_url)?;
        let admin = ReqwestLiveKitAdmin::new_with_observer(
            admin_base,
            config.api_key.clone(),
            config.api_secret.clone(),
            Arc::clone(&observer),
        )?;
        let admin = Arc::new(admin);
        let mut sfu = Self::with_admins(config, admin.clone(), Some(admin));
        sfu.revocation_reporter = Arc::new(RevocationReporter::with_observer(observer));
        Ok(sfu)
    }

    /// Build with a caller-supplied admin client. Used by tests to
    /// inject a recording mock without standing up an HTTP server;
    /// production code goes through [`Self::try_new`] which constructs a
    /// real [`crate::admin::ReqwestLiveKitAdmin`] backed by reqwest.
    pub fn with_admin(config: SfuConfig, admin: Arc<dyn LiveKitAdmin>) -> Self {
        Self::with_admins(config, admin, None)
    }

    /// Build with separate admin interfaces for calls and caption probes.
    pub fn with_admins(
        config: SfuConfig,
        admin: Arc<dyn LiveKitAdmin>,
        caption_probe_admin: Option<Arc<dyn CaptionProbeAdmin>>,
    ) -> Self {
        let runtime = Handle::try_current().ok();
        Self {
            companions: Arc::default(),
            tenant_scope: None,
            ws_url: config.ws_url.clone(),
            credentials: Arc::new(RwLock::new(Arc::new(SfuCredentialSnapshot {
                config,
                admin,
                caption_probe_admin,
            }))),
            calls: Arc::new(DashMap::new()),
            bindings: Arc::new(DashMap::new()),
            binding_changes: Arc::new(Mutex::new(())),
            call_generations: Arc::new(DashMap::new()),
            issued: Arc::new(DashMap::new()),
            registered_at: Arc::default(),
            last_minted_at: Arc::default(),
            absent_streak: Arc::default(),
            revoked: Arc::new(DashMap::new()),
            pending_revocation_ejects: Arc::default(),
            revocation_reporter: Arc::default(),
            desired_grants: Arc::new(DashMap::new()),
            grant_locks: Arc::new(DashMap::new()),
            runtime: runtime.clone(),
            admin_permits: Arc::new(Semaphore::new(ADMIN_CONCURRENCY)),
            teardown_reporter: TeardownReporter {
                runtime,
                sink: None,
                outbox: None,
                state: Arc::new(Mutex::new(TeardownReporterState::default())),
                wake: Arc::new(Notify::new()),
            },
            reconcile_pass_completed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Operational companion state, independent of the call registry.
    pub fn companions(&self) -> &crate::CompanionProbes {
        &self.companions
    }

    /// Construct the next signing keys and admin client for this media
    /// endpoint without changing the live registry or publishing them yet.
    pub fn prepare_credential_rotation(
        &self,
        config: SfuConfig,
        observer: Arc<dyn AdminCallObserver>,
    ) -> Result<PreparedSfuRotation, SfuError> {
        if config.ws_url != self.ws_url {
            return Err(SfuError::SfuEndpointChanged);
        }
        let admin = ReqwestLiveKitAdmin::new_with_observer(
            admin_base_url_from_ws(&config.ws_url)?,
            config.api_key.clone(),
            config.api_secret.clone(),
            observer,
        )?;
        let admin = Arc::new(admin);
        self.prepare_rotation_with_admin(config, admin.clone(), Some(admin))
    }

    fn prepare_rotation_with_admin(
        &self,
        config: SfuConfig,
        admin: Arc<dyn LiveKitAdmin>,
        caption_probe_admin: Option<Arc<dyn CaptionProbeAdmin>>,
    ) -> Result<PreparedSfuRotation, SfuError> {
        if config.ws_url != self.ws_url {
            return Err(SfuError::SfuEndpointChanged);
        }
        Ok(PreparedSfuRotation {
            credentials: Arc::clone(&self.credentials),
            next: Arc::new(SfuCredentialSnapshot {
                config,
                admin,
                caption_probe_admin,
            }),
        })
    }

    /// A dedicated provider's room ownership is fixed for its lifetime,
    /// including while its credentials rotate or its calls drain.
    pub fn with_tenant_scope(mut self, tenant_scope: Option<CallTenantScope>) -> Self {
        self.tenant_scope = tenant_scope;
        self
    }

    fn owns_call(&self, call_id: &CallId) -> bool {
        self.tenant_scope
            .as_ref()
            .is_none_or(|scope| scope.owns_call(call_id))
    }

    /// Filter the provider's untrusted listing before returning any room
    /// for reconciliation, including the SID revalidation listing.
    async fn list_owned_rooms(
        &self,
        site: AdminCallSite,
    ) -> Result<(Vec<ListedRoom>, u64), SfuError> {
        let mut rooms = self.admin().list_rooms(site).await?;
        let mut dropped = 0;
        if let Some(scope) = &self.tenant_scope {
            rooms.retain(|room| {
                let owned = room.name.as_waddle().is_some_and(|id| scope.owns_call(id));
                dropped += u64::from(!owned);
                owned
            });
        }
        Ok((rooms, dropped))
    }

    /// Validate room ownership before participant signing can access credentials.
    fn validate_participant_token_owner(
        &self,
        call_id: &CallId,
        binding_id: Option<CallBindingId>,
    ) -> Result<(), SfuError> {
        // Durable calls must have a room-derived owner. Dedicated keys must
        // never authorize another owner's room, even during provider drain.
        let owner = CallRoomOwner::parse(call_id.as_str());
        if (binding_id.is_some() && owner.is_none())
            || self
                .tenant_scope
                .as_ref()
                .is_some_and(|scope| owner.as_ref().is_none_or(|owner| !scope.owns(owner)))
        {
            return Err(SfuError::BindingUnavailable);
        }
        Ok(())
    }

    /// The one place a participant token is signed: only for a call and
    /// identity the tenant check granted.
    fn mint_participant_token(
        &self,
        grant: &MintGrant,
        capabilities: MediaCapabilities,
        occupant_session: Option<OccupancySessionGeneration>,
        binding_id: Option<CallBindingId>,
    ) -> Result<JoinToken, SfuError> {
        let (call_id, identity) = (grant.call_id(), grant.identity());
        self.validate_participant_token_owner(call_id, binding_id)?;
        let credentials = credential_snapshot(&self.credentials);
        let config = &credentials.config;
        mint_join_token(MintInputs {
            api_key: &config.api_key,
            api_secret: &config.api_secret,
            ws_url: &config.ws_url,
            call_id,
            identity,
            capabilities,
            ttl: config.effective_token_ttl(grant.ttl_cap()),
            occupant_session,
            binding_id,
            max_participants: grant.max_participants(),
        })
    }

    pub fn with_teardown_failure_sink(mut self, sink: TeardownFailureSink) -> Self {
        self.teardown_reporter.sink = Some(sink);
        self
    }

    pub fn teardown_executor(&self) -> LiveKitTeardownExecutor {
        LiveKitTeardownExecutor {
            credentials: Arc::clone(&self.credentials),
            calls: Arc::clone(&self.calls),
            bindings: Arc::clone(&self.bindings),
            binding_changes: Arc::clone(&self.binding_changes),
            issued: Arc::clone(&self.issued),
            revoked: Arc::clone(&self.revoked),
            desired_grants: Arc::clone(&self.desired_grants),
            grant_locks: Arc::clone(&self.grant_locks),
            admin_permits: Arc::clone(&self.admin_permits),
            reconcile_pass_completed: Arc::clone(&self.reconcile_pass_completed),
            allow_missing_entry_before_reconcile: false,
        }
    }

    fn inline_teardown_executor(&self) -> LiveKitTeardownExecutor {
        LiveKitTeardownExecutor {
            allow_missing_entry_before_reconcile: true,
            ..self.teardown_executor()
        }
    }

    pub fn config(&self) -> SfuConfig {
        credential_snapshot(&self.credentials).config.clone()
    }

    /// Number of distinct identities currently registered against
    /// `call_id`. Exposed for test inspection; production code calls
    /// [`Self::unregister_call_participant`] which already returns a
    /// [`CallState`] derived from this.
    pub fn participant_count(&self, call_id: &CallId) -> usize {
        self.calls
            .get(call_id)
            .map(|entry| entry.participants.len())
            .unwrap_or(0)
    }

    /// Number of currently-tracked revoked JTIs. Exposed for tests
    /// to pin the bound on the revocation map.
    #[cfg(test)]
    pub(crate) fn revoked_count(&self) -> usize {
        self.revoked.len()
    }

    /// Number of currently-tracked issued JTIs for `(call, identity)`.
    /// Exposed for test inspection (this crate's FIFO-bound tests and
    /// the `waddle-xmpp` XEP-0166 suite's one-JTI-per-stanza pin,
    /// #1142); production code never branches on it. `#[doc(hidden)]`
    /// signals it is not a stable public surface (it must be `pub`, not
    /// `pub(crate)`, only because the consumer lives in another crate's
    /// integration tests).
    #[doc(hidden)]
    pub fn issued_count(&self, call_id: &CallId, identity: &Identity) -> usize {
        self.issued
            .get(&(call_id.clone(), identity.clone()))
            .map(|e| e.len())
            .unwrap_or(0)
    }

    /// Drop every revocation entry whose original token would have
    /// expired at or before `now`. Called from
    /// [`SfuService::unregister_call_participant`] so the map stays
    /// bounded under steady call churn.
    fn sweep_expired_revoked(&self, now: DateTime<Utc>) {
        self.revoked.retain(|_, exp| *exp > now);
        self.pending_revocation_ejects
            .retain(|(_, _, binding), tokens| {
                if binding.is_none() {
                    tokens.retain(|token| token.is_live_at(now));
                }
                !tokens.is_empty()
            });
        self.revocation_reporter.sweep();
    }

    fn has_pending_revocation_eject(&self, call_id: &CallId, identity: &Identity) -> bool {
        let now = Utc::now();
        self.pending_revocation_ejects
            .get(&(call_id.clone(), identity.clone(), None))
            .is_some_and(|tokens| tokens.iter().any(|token| token.is_live_at(now)))
    }

    fn clear_unbound_revocation_eject(&self, call_id: &CallId, identity: &Identity) {
        self.pending_revocation_ejects
            .remove(&(call_id.clone(), identity.clone(), None));
    }

    /// A revoked JTI is only local state until LiveKit is told to act
    /// on it. Reuse the same participant-eviction path as a full
    /// unregister so the Lane D sink/outbox picks up runtime absence,
    /// saturation, or transient admin failures.
    fn schedule_revocation_eject(&self, call_id: &CallId, identity: &Identity) {
        let (binding_id, generation, room_sid, participant_sid) =
            if let Some(entry) = self.calls.get(call_id) {
                (
                    entry.binding_id,
                    Some(entry.generation),
                    entry.room_sid.clone(),
                    entry
                        .participants
                        .get(identity)
                        .and_then(|state| state.participant_sid.clone()),
                )
            } else {
                (
                    None,
                    self.call_generations
                        .get(call_id)
                        .and_then(|generation| generation.current_generation()),
                    None,
                    None,
                )
            };
        if binding_id.is_some() {
            return;
        }
        self.schedule_remote_teardown(
            call_id.clone(),
            identity.clone(),
            false,
            RemoteTeardownEvidence {
                binding_id,
                generation,
                room_sid,
                participant_sid,
                occupant_session: None,
                unbound_occupant: UnboundOccupantPolicy::Keep,
                // Revocation authority is token state, not a signaling
                // terminate: rejoin protection here is the
                // registration's own clear_unbound_revocation_eject,
                // so no session evidence is attached.
                session: None,
            },
            Some(ParticipantRemovalCause::AuthorizationRevoked),
        );
    }

    fn schedule_pending_revocation_eject_if_needed(&self, call_id: &CallId, identity: &Identity) {
        if self.has_pending_revocation_eject(call_id, identity) {
            self.schedule_revocation_eject(call_id, identity);
        }
    }

    fn guard_and_learn_observed_sids(
        call_id: &CallId,
        identity: &Identity,
        entry: &mut CallEntry,
        observed_sids: Option<&ObservedCallSids>,
        direction: SidObservationDirection,
        observed_at: DateTime<Utc>,
        session_gate: SessionGate<'_>,
    ) -> SidGuardDisposition {
        let Some(observed_sids) = observed_sids else {
            return SidGuardDisposition::Applied {
                participant_rejoined: false,
            };
        };
        if entry.binding_id != observed_sids.binding_id {
            return SidGuardDisposition::StaleSid;
        }
        let identity_is_tracked = entry.participants.contains_key(identity);
        let mut participant_rejoined = false;
        if entry.participants.get(identity).is_some_and(|state| {
            matches!((state.occupant_session, observed_sids.media_generation),
                (Some(current), Some(observed)) if current != observed)
        }) {
            return SidGuardDisposition::StaleSid;
        }

        if matches!(direction, SidObservationDirection::Leave)
            && matches!(session_gate, SessionGate::Any | SessionGate::Tracked)
            && entry.participants.get(identity).is_some_and(|state| {
                state.occupant_session.is_some() && state.participant_sid.is_none()
            })
        {
            // A leave's carried SID cannot establish a bound registration's
            // first media observation: it may name the displaced participant.
            // Even a genuine first leave waits for join/poll evidence or a
            // confirmed ghost sweep; explicit caller-scoped departures apply.
            return SidGuardDisposition::StaleSid;
        }

        // Validate the room SID before mutating the entry. A join from a
        // different room incarnation is retryable: the authoritative room
        // listing must rotate the stored fence before a redelivery may
        // advance participant state. Leaves remain strict stale no-ops.
        if let Some(room_sid) = observed_sids.room_sid.as_ref() {
            if let Some(stored_room_sid) = entry.room_sid.as_ref() {
                if stored_room_sid != room_sid {
                    return match direction {
                        SidObservationDirection::Join => {
                            tracing::info!(
                                call_id = %call_id,
                                identity = %identity.as_livekit_identity(),
                                room_sid = %room_sid,
                                stored_room_sid = %stored_room_sid,
                                "LiveKit join deferred until room sid rotation is reconciled"
                            );
                            SidGuardDisposition::RoomRotationPending
                        }
                        SidObservationDirection::Leave => {
                            tracing::warn!(
                                call_id = %call_id,
                                identity = %identity.as_livekit_identity(),
                                room_sid = %room_sid,
                                stored_room_sid = %stored_room_sid,
                                "LiveKit event ignored as stale: room sid mismatch"
                            );
                            SidGuardDisposition::StaleSid
                        }
                    };
                }
            }
        }

        if let Some(participant_sid) = observed_sids.participant_sid.as_ref() {
            if let Some(state) = entry.participants.get_mut(identity) {
                if let Some(stored_participant_sid) = state.participant_sid.as_ref() {
                    if stored_participant_sid != participant_sid {
                        match direction {
                            SidObservationDirection::Join => {
                                // A join may only ADVANCE the sid when its
                                // event time postdates the stored sid's
                                // event lineage: the delivery ledger
                                // deliberately re-executes `processing`
                                // events, so a stale redelivered join for
                                // the PREVIOUS incarnation can arrive after
                                // the reconnect's join was processed —
                                // rolling the fence backward would let the
                                // old leave clear the live participant
                                // (#1612 review round 12). Unknown event
                                // times keep the prior advance semantics.
                                if let (Some(event_at), Some(stored_event_at)) = (
                                    observed_sids.observed_event_at,
                                    state.participant_sid_event_at,
                                ) {
                                    if event_at < stored_event_at {
                                        tracing::warn!(
                                            call_id = %call_id,
                                            identity = %identity.as_livekit_identity(),
                                            participant_sid = %participant_sid,
                                            stored_participant_sid = %stored_participant_sid,
                                            "LiveKit join ignored as stale: event time predates \
                                             the stored sid's lineage"
                                        );
                                        return SidGuardDisposition::StaleSid;
                                    }
                                    // `createdAt` is whole seconds, so a
                                    // legitimate same-second reconnect and a
                                    // stale redelivery are indistinguishable
                                    // at equality. Neither overwrite nor
                                    // stale-ack: keep the stored fence,
                                    // mark the lineage CONTESTED so a
                                    // delayed leave matching the retained
                                    // fence cannot clear the live
                                    // reconnect, and let the occupancy
                                    // reconcile resolve which sid is live
                                    // (#1612 review rounds 13-14).
                                    if event_at == stored_event_at {
                                        tracing::info!(
                                            call_id = %call_id,
                                            identity = %identity.as_livekit_identity(),
                                            participant_sid = %participant_sid,
                                            stored_participant_sid = %stored_participant_sid,
                                            "LiveKit join with equal event time is unordered; \
                                             deferring sid resolution to reconciliation"
                                        );
                                        state.participant_sid_contested_at = Some(observed_at);
                                        state.advance_registration_revision();
                                        return SidGuardDisposition::Applied {
                                            participant_rejoined: false,
                                        };
                                    }
                                }
                                tracing::info!(
                                    call_id = %call_id,
                                    identity = %identity.as_livekit_identity(),
                                    participant_sid = %participant_sid,
                                    stored_participant_sid = %stored_participant_sid,
                                    "LiveKit join advanced the participant sid for a new participant incarnation"
                                );
                                state.participant_sid = Some(participant_sid.clone());
                                state.advance_registration_revision();
                                state.participant_sid_observed_at = Some(observed_at);
                                state.participant_sid_event_at = observed_sids.observed_event_at;
                                state.participant_sid_contested_at = None;
                                state.first_registered_at = observed_at;
                                state.registered_without_mint = true;
                                participant_rejoined = true;
                            }
                            SidObservationDirection::Leave => {
                                tracing::warn!(
                                    call_id = %call_id,
                                    identity = %identity.as_livekit_identity(),
                                    participant_sid = %participant_sid,
                                    stored_participant_sid = %stored_participant_sid,
                                    "LiveKit event ignored as stale: participant sid mismatch"
                                );
                                return SidGuardDisposition::StaleSid;
                            }
                        }
                    } else if matches!(direction, SidObservationDirection::Leave)
                        && state.participant_sid_contested_at.is_some()
                    {
                        // The stored fence matches, but its lineage is
                        // contested by an unordered same-second join:
                        // this leave may belong to the departed twin
                        // while the OTHER sid is the live reconnect.
                        // Defer the destructive clear; the occupancy
                        // reconcile either advances the fence (making
                        // a redelivered leave mismatch) or removes a
                        // genuinely absent participant via the absent
                        // streak (#1612 review round 14).
                        tracing::warn!(
                            call_id = %call_id,
                            identity = %identity.as_livekit_identity(),
                            participant_sid = %participant_sid,
                            "LiveKit leave deferred: participant sid lineage is contested \
                             by an unordered same-second join"
                        );
                        return SidGuardDisposition::StaleSid;
                    }
                }
            }
        }

        if matches!(direction, SidObservationDirection::Join) {
            if let (Some(state), Some(generation)) = (
                entry.participants.get_mut(identity),
                observed_sids.media_generation,
            ) {
                if state.media_generation != Some(generation) {
                    state.media_generation = Some(generation);
                    state.advance_registration_revision();
                }
            }
            if let Some(state) = entry.participants.get_mut(identity) {
                state.participant_sid_observed_at = Some(observed_at);
            }
        }
        // First-SID learning is restricted to Join-direction
        // observations (a `participant_joined` webhook or the
        // authoritative occupancy listing). A Leave-direction event can
        // be a delayed echo of the PREVIOUS same-name room arriving
        // before the new room's join: learning its sids here would
        // poison the fresh entry as if the old incarnation were
        // current, let the destructive teardown proceed against the new
        // call, and make the real join un-repairable because it then
        // conflicts with the poisoned fence (#1612 review).
        if matches!(direction, SidObservationDirection::Join) {
            if identity_is_tracked && entry.room_sid.is_none() {
                entry.room_sid.clone_from(&observed_sids.room_sid);
                if observed_sids.room_sid.is_some() {
                    entry.room_sid_observed_at = Some(observed_at);
                }
            }
            if let Some(state) = entry.participants.get_mut(identity) {
                if state.participant_sid.is_none() {
                    state
                        .participant_sid
                        .clone_from(&observed_sids.participant_sid);
                    if observed_sids.participant_sid.is_some() {
                        state.advance_registration_revision();
                        state.participant_sid_observed_at = Some(observed_at);
                        state.participant_sid_event_at = observed_sids.observed_event_at;
                    }
                }
            }
        }

        SidGuardDisposition::Applied {
            participant_rejoined,
        }
    }

    fn preparation_context(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> (
        ParticipantRegistrationExpectation,
        Option<PreparationAnchor>,
    ) {
        let entry = self.calls.get(call_id);
        let participant = entry
            .as_ref()
            .and_then(|entry| entry.participants.get(identity));
        (
            ParticipantRegistrationExpectation {
                revision: participant.map(|participant| participant.registration_revision),
                publication_revision: uuid::Uuid::new_v4(),
                call_binding_id: self.binding_id(call_id),
            },
            PreparationAnchor::from_participant(participant),
        )
    }

    /// Retry one transient probe/observation failure without adopting a newer
    /// signaling request's registration as this request's publication authority.
    async fn prepare_registration(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Result<ParticipantRegistrationExpectation, ParticipantPreparationError> {
        let (initial, anchor) = self.preparation_context(call_id, identity);
        for attempt in 0..2 {
            let _permit = self
                .admin_permits
                .acquire()
                .await
                .map_err(|_| ParticipantPreparationError::ContextUnavailable)?;
            let (expected, current_anchor) = self.preparation_context(call_id, identity);
            if current_anchor != anchor || initial.call_binding_id != expected.call_binding_id {
                return Err(ParticipantPreparationError::Superseded);
            }
            let result = self
                .prepare_registration_attempt(call_id, identity, expected, anchor.as_ref())
                .await;
            match result {
                Err(
                    ParticipantPreparationError::ProviderUnavailable
                    | ParticipantPreparationError::ObservationChanged,
                ) if attempt == 0 => {}
                outcome => return outcome,
            }
        }
        Err(ParticipantPreparationError::ObservationChanged)
    }

    /// Seed only provider evidence under this attempt's registration and
    /// observation fence; the original signaling anchor remains immutable.
    async fn prepare_registration_attempt(
        &self,
        call_id: &CallId,
        identity: &Identity,
        expected: ParticipantRegistrationExpectation,
        anchor: Option<&PreparationAnchor>,
    ) -> Result<ParticipantRegistrationExpectation, ParticipantPreparationError> {
        let started = Utc::now();
        let room_sid = self
            .admin()
            .lookup_room(AdminCallSite::Admission, call_id)
            .await
            .map_err(|_| ParticipantPreparationError::ProviderUnavailable)?
            .and_then(|room| room.sid);
        let occupancy = self
            .admin()
            .room_occupancy(AdminCallSite::Admission, call_id)
            .await
            .map_err(|_| ParticipantPreparationError::ProviderUnavailable)?;
        let confirmed_room_sid = self
            .admin()
            .lookup_room(AdminCallSite::Admission, call_id)
            .await
            .map_err(|_| ParticipantPreparationError::ProviderUnavailable)?
            .and_then(|room| room.sid);
        if confirmed_room_sid != room_sid {
            return Err(ParticipantPreparationError::ObservationChanged);
        }
        let live = occupancy
            .waddle
            .into_iter()
            .find(|live| &live.identity == identity && live.binding_id == expected.call_binding_id);
        let _binding_guard = self
            .binding_changes
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.binding_id(call_id) != expected.call_binding_id {
            return Err(ParticipantPreparationError::Superseded);
        }
        let mut entry = match self.calls.entry(call_id.clone()) {
            dashmap::Entry::Occupied(entry) => entry.into_ref(),
            dashmap::Entry::Vacant(entry) => {
                if anchor.is_some() {
                    return Err(ParticipantPreparationError::Superseded);
                }
                if expected.revision.is_some() {
                    return Err(ParticipantPreparationError::ObservationChanged);
                }
                let Some(live) = live.as_ref() else {
                    return Ok(expected);
                };
                let now = Utc::now();
                let generation = self.next_call_generation(call_id, 0);
                let mut participants = HashMap::new();
                participants.insert(
                    identity.clone(),
                    ParticipantState::restored(
                        now,
                        live.participant_sid.clone(),
                        live.media_generation,
                    ),
                );
                self.registered_at
                    .insert((call_id.clone(), identity.clone()), now);
                let entry = entry.insert(CallEntry {
                    binding_id: self.binding_id(call_id),
                    generation,
                    created_at: now,
                    room_sid,
                    room_sid_observed_at: Some(started),
                    participants,
                });
                return Ok(ParticipantRegistrationExpectation {
                    revision: entry
                        .participants
                        .get(identity)
                        .map(|state| state.registration_revision),
                    ..expected
                });
            }
        };
        let current = entry.participants.get(identity);
        if PreparationAnchor::from_participant(current).as_ref() != anchor {
            return Err(ParticipantPreparationError::Superseded);
        }
        if current.map(|state| state.registration_revision) != expected.revision
            || entry.room_sid_observed_at.is_some_and(|at| at > started)
            || current.is_some_and(|state| {
                state
                    .participant_sid_observed_at
                    .is_some_and(|at| at > started)
            })
        {
            return Err(ParticipantPreparationError::ObservationChanged);
        }
        if let Some(live) = live {
            let now = Utc::now();
            let participant = entry
                .participants
                .entry(identity.clone())
                .or_insert_with(|| {
                    self.registered_at
                        .insert((call_id.clone(), identity.clone()), now);
                    ParticipantState::new(now)
                });
            participant.participant_sid = live.participant_sid;
            participant.media_generation = live.media_generation;
            participant.participant_sid_observed_at = Some(started);
            participant.participant_sid_event_at = None;
            participant.participant_sid_contested_at = None;
            participant.advance_registration_revision();
            entry.room_sid = room_sid;
            entry.room_sid_observed_at = Some(started);
        }
        Ok(ParticipantRegistrationExpectation {
            revision: entry
                .participants
                .get(identity)
                .map(|state| state.registration_revision),
            ..expected
        })
    }

    /// Shared body of `register_call_participant` /
    /// `register_call_participant_with_session`. The registration and
    /// its session binding are written under ONE call-entry guard so a
    /// concurrent session-scoped teardown can never observe the new
    /// registration carrying the previous session's binding or a
    /// half-updated one (#1608). A registration without a binding
    /// (`session = None`) — the 1:1 paths and non-signaling callers —
    /// clears any previous binding for the same reason: it belongs to
    /// a NEW session the registry knows no identifier for.
    fn register_participant_with_binding(
        &self,
        call_id: &CallId,
        identity: &Identity,
        session: Option<&SessionBinding>,
        occupant_session: Option<OccupancySessionGeneration>,
        publication: Option<(&JoinToken, ParticipantRegistrationExpectation)>,
    ) -> bool {
        if publication
            .is_some_and(|(_, expected)| expected.call_binding_id != self.binding_id(call_id))
        {
            return false;
        }
        let registration_revision = publication
            .map(|(_, expected)| expected.publication_revision)
            .unwrap_or_else(uuid::Uuid::new_v4);
        // Preserve the established issued -> calls lock order used by minting.
        // Reserving the entry does not allocate a token bucket. Failed CAS
        // and successful registration without a token keep a vacant bucket vacant.
        let issued_entry = (publication.is_some() || occupant_session.is_some())
            .then(|| self.issued.entry((call_id.clone(), identity.clone())));
        let call_entry = self.calls.entry(call_id.clone());
        // A departure may have waited ahead of us; stamp publication only
        // after both locks are acquired so its sweep recognizes this token
        // as a later mint.
        let now = Utc::now();
        let mut protected_from_empty_bucket_eject = false;
        let mut displaced_generation = None;
        let mut retirement = None;
        let _call_entry = match call_entry {
            dashmap::Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                if let Some((_, expected)) = publication {
                    let current = entry
                        .participants
                        .get(identity)
                        .map(|participant| participant.registration_revision);
                    if current != expected.revision {
                        return false;
                    }
                }
                if entry.participants.is_empty() {
                    entry.generation =
                        self.next_call_generation(call_id, entry.generation.as_u64());
                    entry.room_sid = None;
                    // A reused temporarily-empty entry IS a new
                    // incarnation: refresh the freshness stamps too, or
                    // an in-flight `ListRooms` snapshot of the previous
                    // room would pass the `created_at` gate and stamp
                    // the old sid onto this fresh registration (#1612
                    // review round 11).
                    entry.created_at = now;
                    entry.room_sid_observed_at = None;
                }
                entry
                    .participants
                    .entry(identity.clone())
                    .and_modify(|participant| {
                        if let Some(next) = occupant_session {
                            let previous = participant
                                .media_generation
                                .or(participant.occupant_session);
                            let replaced =
                                participant.occupant_session.is_some_and(|old| old != next)
                                    || previous.is_some_and(|old| old != next);
                            if replaced {
                                displaced_generation = participant
                                    .occupant_session
                                    .filter(|previous| *previous != next);
                                retirement = previous.filter(|old| *old != next).and_then(|old| {
                                    retirement_intent(
                                        call_id,
                                        entry.binding_id,
                                        identity,
                                        entry.room_sid.clone(),
                                        participant.participant_sid.clone(),
                                        Some(old),
                                    )
                                });
                                if let Some(intent) = retirement.as_mut() {
                                    if participant.occupant_session == intent.occupant_session {
                                        intent.session = participant.session.clone();
                                    }
                                }
                                participant.participant_sid = None;
                                participant.media_generation = None;
                                participant.participant_sid_observed_at = None;
                                participant.participant_sid_event_at = None;
                                participant.participant_sid_contested_at = None;
                                participant.first_registered_at = now;
                            }
                        }
                        participant.registration_revision = registration_revision;
                        participant.signaling_revision = registration_revision;
                        participant.session = session.cloned();
                        participant.occupant_session = occupant_session;
                        if publication.is_some() {
                            protected_from_empty_bucket_eject = participant.registered_without_mint;
                            participant.registered_without_mint = false;
                        }
                    })
                    .or_insert_with(|| ParticipantState {
                        registration_revision,
                        session: session.cloned(),
                        occupant_session,
                        ..ParticipantState::new(now)
                    });
                occupied.into_ref()
            }
            dashmap::Entry::Vacant(entry) => {
                if publication.is_some_and(|(_, expected)| expected.revision.is_some()) {
                    return false;
                }
                let generation = self.next_call_generation(call_id, 0);
                let mut participants = HashMap::new();
                participants.insert(
                    identity.clone(),
                    ParticipantState {
                        registration_revision,
                        session: session.cloned(),
                        occupant_session,
                        ..ParticipantState::new(now)
                    },
                );
                entry.insert(CallEntry {
                    binding_id: self.binding_id(call_id),
                    generation,
                    created_at: now,
                    room_sid: None,
                    room_sid_observed_at: None,
                    participants,
                })
            }
        };
        let issued = issued_entry.and_then(|entry| match entry {
            dashmap::Entry::Occupied(entry) => Some(entry.into_ref()),
            dashmap::Entry::Vacant(entry) => publication.map(|_| entry.insert(Vec::new())),
        });
        if let Some(mut issued) = issued {
            if let Some(displaced) = displaced_generation {
                for credential in issued.extract_if(.., |credential| {
                    credential.occupant_session == Some(displaced)
                }) {
                    self.retire_issued_credential(call_id, identity, credential);
                }
            }
            if let Some((token, expected)) = publication {
                while issued.len() >= MAX_ISSUED_PER_PARTICIPANT {
                    let evicted = issued.remove(0);
                    self.retire_issued_credential(call_id, identity, evicted);
                }
                self.last_minted_at
                    .insert((call_id.clone(), identity.clone()), now);
                issued.push(IssuedJti {
                    jti: token.jti.clone(),
                    exp: token.expires_at,
                    binding_id: expected.call_binding_id,
                    protected_from_empty_bucket_eject,
                    minted_at: now,
                    occupant_session,
                });
                self.clear_unbound_revocation_eject(call_id, identity);
            }
        }
        // This registration is only reachable through the authorized
        // Jingle gate (the webhook path uses
        // `register_call_participant_observed`), and production mints
        // the join token BEFORE registering. A delayed old departure
        // sweeping between that mint and this register can revoke the
        // fresh token and arm an eject the mint-time clear already
        // missed — so the authorized registration clears it again
        // (#1612 review round 9).
        if publication.is_none() {
            self.clear_unbound_revocation_eject(call_id, identity);
        }
        // Stamp (or refresh) the registration time so the
        // reconciliation backstop's grace window is measured from the
        // most recent (re)join, not a stale earlier attempt. A
        // (re-)registration also resets the absence streak (#1127):
        // any prior not-seen observations belong to the previous
        // connection attempt.
        self.registered_at
            .insert((call_id.clone(), identity.clone()), now);
        self.absent_streak
            .remove(&(call_id.clone(), identity.clone()));
        // Publish the obligation under the same CAS guard as the new
        // registration. A following takeover cannot observe this
        // publication before its displaced-media receipt is visible.
        let staged = retirement
            .map(|retirement| self.teardown_reporter.stage(std::iter::once(retirement)))
            .unwrap_or_default();
        drop(_call_entry);
        self.sweep_expired_revoked(Utc::now());
        self.teardown_reporter.dispatch(staged);
        true
    }

    /// Session-gated local-only cleanup shared by the trait's plain
    /// and session-scoped `note_participant_left` entry points
    /// (#1608). LiveKit's `participant_left` webhook is the SFU
    /// acknowledging it already removed the participant — usually
    /// because we asked it to. Doing only the local cleanup avoids a
    /// feedback loop where the webhook fires another
    /// `RemoveParticipant` against an already-removed participant.
    fn note_participant_left_gated(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        session_gate: SessionGate<'_>,
    ) -> SessionScopedTeardown {
        let clear = match self.clear_local_state(call_id, identity, observed_sids, session_gate) {
            ClearDisposition::Cleared(clear) => clear,
            ClearDisposition::SessionMismatch | ClearDisposition::NeedsRoom => {
                return SessionScopedTeardown::SessionMismatch
            }
            ClearDisposition::StaleSid => {
                return SessionScopedTeardown::Applied(TeardownDisposition::StaleSid);
            }
            ClearDisposition::NoCall => {
                return SessionScopedTeardown::Applied(TeardownDisposition::Applied(
                    CallState::Active { remaining: 0 },
                ));
            }
        };

        let state = if clear.was_present && clear.emptied {
            CallState::Ended
        } else {
            CallState::Active {
                remaining: clear.remaining,
            }
        };
        SessionScopedTeardown::Applied(TeardownDisposition::Applied(state))
    }

    /// Session-gated unregister shared by the trait's plain and
    /// session-scoped teardown entry points (#1608). On
    /// `SessionMismatch` NOTHING has been mutated and no SFU-side
    /// eviction is scheduled.
    fn unregister_participant_gated(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        session_gate: SessionGate<'_>,
        removal_cause: Option<ParticipantRemovalCause>,
    ) -> SessionScopedTeardown {
        // A dedicated provider may have been assembled before a runtime
        // was entered. Never bypass its durable writer on that account.
        if self.runtime.is_none() && self.teardown_reporter.outbox.is_some() {
            let Ok(runtime) = Handle::try_current() else {
                let (_, wait) =
                    tokio::sync::watch::channel(Some(crate::TeardownResolution::Abandoned));
                return SessionScopedTeardown::Applied(TeardownDisposition::Pending(
                    crate::TeardownReceipt(wait),
                ));
            };
            let mut active = self.clone();
            active.runtime = Some(runtime.clone());
            active.teardown_reporter.runtime = Some(runtime);
            return active.begin_departure(
                call_id,
                identity,
                observed_sids,
                session_gate,
                removal_cause,
            );
        }
        if self.runtime.is_some() && self.teardown_reporter.sink.is_some() {
            return self.begin_departure(
                call_id,
                identity,
                observed_sids,
                session_gate,
                removal_cause,
            );
        }
        let clear = self.clear_local_state(call_id, identity, observed_sids, session_gate);
        let (
            was_present,
            emptied,
            binding_id,
            generation,
            room_sid,
            participant_sid,
            removed_session,
            removed_occupant_session,
            unbound_occupant,
            remaining,
        ) = match clear {
            ClearDisposition::Cleared(ClearOutcome {
                was_present,
                emptied,
                binding_id,
                generation,
                room_sid,
                participant_sid,
                removed_session,
                removed_occupant_session,
                unbound_occupant,
                remaining,
            }) => (
                was_present,
                emptied,
                binding_id,
                Some(generation),
                room_sid,
                participant_sid,
                removed_session,
                removed_occupant_session,
                unbound_occupant,
                remaining,
            ),
            ClearDisposition::SessionMismatch | ClearDisposition::NeedsRoom => {
                return SessionScopedTeardown::SessionMismatch
            }
            ClearDisposition::StaleSid => {
                return SessionScopedTeardown::Applied(TeardownDisposition::StaleSid);
            }
            ClearDisposition::NoCall => {
                return SessionScopedTeardown::Applied(TeardownDisposition::Applied(
                    CallState::Active { remaining: 0 },
                ));
            }
        };

        let state = if was_present && emptied {
            CallState::Ended
        } else {
            // `Active { remaining }` covers two cases that look the
            // same to the caller (don't broadcast "call ended"): the
            // normal "other participants are still here" path, and
            // the defensive "this participant was never registered"
            // path where `remaining == 0` does not imply we just
            // emptied a known-active call. Treating an unknown
            // identity as `Ended` would broadcast a phantom
            // call-ended signal to the MUC.
            CallState::Active { remaining }
        };

        // Schedule the LiveKit-side evict. `RemoveParticipant` always
        // runs (LiveKit may know about the participant even when our
        // local registry has lost track — federation, stale state).
        // `DeleteRoom` only fires when the atomic conditional removal
        // confirmed we just emptied a call we previously tracked
        // (#1129 — a concurrent joiner keeps `emptied == false`), and
        // the spawn re-checks the registry inside the future to close
        // the rejoin race.
        let we_just_emptied = was_present && emptied;
        self.schedule_remote_teardown(
            call_id.clone(),
            identity.clone(),
            we_just_emptied,
            RemoteTeardownEvidence {
                binding_id,
                generation,
                room_sid,
                participant_sid,
                session: removed_session,
                occupant_session: removed_occupant_session,
                unbound_occupant,
            },
            removal_cause,
        );

        SessionScopedTeardown::Applied(TeardownDisposition::Applied(state))
    }

    fn clear_local_state(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        session_gate: SessionGate<'_>,
    ) -> ClearDisposition {
        if observed_sids.is_some_and(|observed| observed.binding_id != self.binding_id(call_id)) {
            return ClearDisposition::StaleSid;
        }
        let now = match session_gate {
            SessionGate::Persisted(departure) => departure.cutoff,
            _ => Utc::now(),
        };
        let mut entry = match self.calls.get_mut(call_id) {
            Some(entry) => entry,
            None if matches!(
                session_gate,
                SessionGate::Tracked | SessionGate::Registration(_)
            ) =>
            {
                return ClearDisposition::SessionMismatch;
            }
            None => return ClearDisposition::NoCall,
        };
        // Gate and observation share this entry guard; a stale caller cannot
        // mutate observation state or clear a rebound registration.
        if !session_gate.accepts(entry.participants.get(identity)) {
            return ClearDisposition::SessionMismatch;
        }
        if let SessionGate::Persisted(departure) = session_gate {
            if entry.binding_id != departure.participant.binding_id
                || Some(entry.generation) != departure.participant.generation
                || (departure.participant.room_sid.is_some()
                    && entry.room_sid != departure.participant.room_sid)
            {
                return ClearDisposition::SessionMismatch;
            }
            if !departure.room && departure.revision.is_some() && entry.participants.len() == 1 {
                return ClearDisposition::NeedsRoom;
            }
        }
        if matches!(
            Self::guard_and_learn_observed_sids(
                call_id,
                identity,
                entry.value_mut(),
                observed_sids,
                SidObservationDirection::Leave,
                now,
                session_gate,
            ),
            SidGuardDisposition::StaleSid
        ) {
            return ClearDisposition::StaleSid;
        }
        let participant_sid = entry
            .participants
            .get(identity)
            .and_then(|participant| participant.participant_sid.clone());
        let removed_session = entry
            .participants
            .get(identity)
            .and_then(|participant| participant.session.clone());
        // An accepted unbound clear (`TearDown`) keeps the PRESENTED generation
        // as its durable fence: a same-FullJID replacement registering before
        // the durable retry then fails the occupant comparison (#1703).
        let removed_occupant_session = entry
            .participants
            .get(identity)
            .and_then(|participant| participant.occupant_session)
            .or(match session_gate {
                SessionGate::Occupant { presented, .. } => Some(presented),
                SessionGate::Any
                | SessionGate::Tracked
                | SessionGate::Presented(_)
                | SessionGate::Registration(_)
                | SessionGate::Persisted(_) => None,
            });
        let unbound_occupant = match session_gate {
            SessionGate::Occupant { unbound, .. } => unbound,
            SessionGate::Any
            | SessionGate::Tracked
            | SessionGate::Presented(_)
            | SessionGate::Registration(_)
            | SessionGate::Persisted(_) => UnboundOccupantPolicy::Keep,
        };
        let room_sid = entry.room_sid.clone();
        let was_present = entry.participants.remove(identity).is_some();
        let binding_id = entry.binding_id;
        let generation = entry.generation;
        drop(entry);

        // Revoke only tokens minted BEFORE this departure was observed
        // (#1612 review round 8): between dropping the entry guard and
        // this sweep, a concurrent Jingle initiate can mint a replacement
        // token for the same (call, identity). That fresh JTI belongs to
        // the NEW incarnation — capturing it here would revoke it and arm
        // a pending eject that later disconnects the newly authorized
        // caller once their `participant_joined` arrives.
        let revocation_cutoff = binding_id
            .and_then(|_| observed_sids.and_then(|sids| sids.observed_event_at))
            .map_or(now, |cutoff| cutoff.min(now));
        let key = (call_id.clone(), identity.clone());
        if let dashmap::Entry::Occupied(mut bucket) = self.issued.entry(key.clone()) {
            // A same-tick mint is ambiguous. Preserve it and any tokens
            // belonging to another binding.
            let mut revocations = Vec::new();
            for token in bucket.get_mut().extract_if(.., |token| {
                token.binding_id == binding_id && token.minted_at < revocation_cutoff
            }) {
                revocations.push(token.revocation());
                self.revoked.insert(token.jti, token.exp);
            }
            let replacement_minted = bucket
                .get()
                .iter()
                .any(|token| token.binding_id == binding_id);
            // Only the legacy identity-wide eject is superseded by a mint.
            if binding_id.is_some() || !replacement_minted {
                self.arm_pending_revocation_eject(call_id, identity, binding_id, revocations);
            }
            // Keep the mint timestamp update under the same guard as the mint.
            if bucket.get().is_empty() {
                self.last_minted_at.remove(&key);
                bucket.remove();
            }
        }
        self.registered_at.remove(&key);
        self.absent_streak
            .remove(&(call_id.clone(), identity.clone()));
        // Dropping a queued grant intent here is correct, and load-bearing
        // to reason about: every caller of `clear_local_state` means the
        // participant is gone or is being removed, so a pending downgrade
        // has nothing left to apply.
        //   - `unregister_call_participant` also schedules
        //     `RemoveParticipant`, which strictly supersedes any grant
        //     change; and if that admin call fails, the participant is by
        //     then no longer an occupant, so the voice-reconciliation
        //     backstop evicts them.
        //   - `note_participant_left` runs because LiveKit told us they
        //     already left.
        //   - the reconciliation sweep only clears participants LiveKit
        //     has confirmed absent across consecutive passes.
        // A new caller that does NOT imply departure must not reuse this
        // path, or it would silently discard a downgrade for someone still
        // publishing.
        self.desired_grants
            .remove(&(call_id.clone(), identity.clone()));
        // `grant_locks` is deliberately NOT cleared here: a push task
        // may still hold this key's mutex, and dropping the entry would
        // let a post-rejoin push create a fresh mutex and run
        // concurrently with it — the exact interleaving the per-key
        // lock exists to prevent. The lock is reaped by the last task
        // to release it (see `schedule_permission_update`).
        self.sweep_expired_revoked(Utc::now());

        // Atomic conditional removal: only drop the call entry if it
        // is *still* empty at removal time (see doc comment above).
        let emptied = self
            .calls
            .remove_if(call_id, |_, entry| {
                entry.binding_id == binding_id
                    && entry.generation == generation
                    && entry.participants.is_empty()
            })
            .is_some();
        let remaining = if emptied {
            0
        } else {
            self.calls
                .get(call_id)
                .map(|entry| entry.participants.len())
                .unwrap_or(0)
        };
        if emptied {
            self.mark_call_cleared(call_id, generation, now);
        }

        ClearDisposition::Cleared(ClearOutcome {
            was_present,
            emptied,
            binding_id,
            generation,
            room_sid,
            participant_sid,
            removed_session,
            removed_occupant_session,
            unbound_occupant,
            remaining,
        })
    }

    /// Fire-and-forget the LiveKit admin REST calls that mirror a
    /// local unregister. `RemoveParticipant` always runs because
    /// LiveKit may know about the participant even when our local
    /// registry has lost track of them (stale state, alternate
    /// federation entry). `DeleteRoom` only fires when we *know* we
    /// just emptied a call — gated on `was_present && remaining == 0`
    /// at the call site — and even then re-checks `calls` inside the
    /// spawn to close the rejoin race: another participant may have
    /// registered in the same tick, in which case kicking the room
    /// would evict them too — and then confirmed against LiveKit's
    /// own participant list, because local emptiness says nothing
    /// about participants registered on another replica (#1445); see
    /// [`LiveKitTeardownExecutor::delete_room_if_empty`]. Spawn target is the
    /// runtime handle captured at construction. When none is attached, when
    /// the admin semaphore is saturated, or when an admitted admin call
    /// fails, the corresponding typed effect is handed to
    /// `teardown_failure_sink` for durable retry. The availability gate
    /// bounds both in-flight calls and spawned tasks during a teardown burst.
    ///
    /// Durable hangups take the separate `begin_departure` path. This helper
    /// also serves token-only ejection and embedders without a durable writer.
    fn schedule_remote_teardown(
        &self,
        call_id: CallId,
        identity: Identity,
        we_just_emptied: bool,
        evidence: RemoteTeardownEvidence,
        removal_cause: Option<ParticipantRemovalCause>,
    ) {
        let RemoteTeardownEvidence {
            binding_id,
            generation,
            room_sid,
            participant_sid,
            session,
            occupant_session,
            unbound_occupant,
        } = evidence;
        let participant_intent = CallTeardownIntentLite {
            call_id: call_id.clone(),
            binding_id,
            target: match removal_cause {
                Some(cause) => TeardownTargetLite::RemovedParticipant {
                    identity: identity.clone(),
                    participant_sid,
                    cause,
                },
                None => TeardownTargetLite::Participant {
                    identity: identity.clone(),
                    participant_sid,
                },
            },
            generation,
            room_sid: room_sid.clone(),
            occupant_session,
            unbound_occupant,
            session,
        };
        let room_intent = we_just_emptied.then(|| CallTeardownIntentLite {
            call_id: call_id.clone(),
            binding_id,
            target: TeardownTargetLite::Room,
            generation,
            room_sid,
            occupant_session: None,
            unbound_occupant: UnboundOccupantPolicy::Keep,
            session: None,
        });
        let report_all = || {
            self.teardown_reporter
                .report(std::iter::once(participant_intent.clone()).chain(room_intent.clone()));
        };
        if binding_id.is_some() {
            // Bound teardown must run through the durable outbox's incarnation
            // fence, not an uncoordinated inline provider RPC after reuse.
            report_all();
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            // Invoking the sink still reports the typed effects to non-async
            // embedders. Production construction always captures a runtime;
            // without one there is no executor on which an async persistence
            // implementation could make progress.
            report_all();
            return;
        };
        // Do not create a future that can wait indefinitely behind the
        // semaphore. Saturation hands the effects directly to the durable
        // retry sink, bounding the number of spawned teardown tasks.
        let permit = match Arc::clone(&self.admin_permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                report_all();
                return;
            }
        };
        self.teardown_reporter
            .report(std::iter::once(participant_intent.clone()).chain(room_intent.clone()));
        let executor = self.inline_teardown_executor();
        runtime.spawn(async move {
            let _permit = permit;
            let _ = executor.execute(&participant_intent).await;
            if we_just_emptied {
                let _ = executor
                    .delete_room_if_empty(
                        &call_id,
                        Some(&identity),
                        binding_id,
                        generation,
                        room_intent
                            .as_ref()
                            .and_then(|intent| intent.room_sid.as_ref()),
                    )
                    .await;
            }
        });
    }

    /// Move every outstanding JTI for `(call_id, identity)` into the
    /// revocation map WITHOUT touching the participant registry. Used
    /// on a mid-call grant downgrade: the participant stays in the
    /// call (listen-only), and their pre-downgrade tokens are marked
    /// spent.
    ///
    /// LiveKit ignores the revoked map on join, so the active
    /// enforcement here is the paired `UpdateParticipant` push, not
    /// the map write itself. A later join with a stale token is
    /// converged by re-asserting the latest grants on
    /// `participant_joined`.
    fn revoke_issued_tokens(&self, call_id: &CallId, identity: &Identity) {
        if let Some((_, issued)) = self.issued.remove(&(call_id.clone(), identity.clone())) {
            for issued in issued {
                self.revoked.insert(issued.jti, issued.exp);
            }
        }
        self.sweep_expired_revoked(Utc::now());
    }

    /// Fire-and-forget the LiveKit admin `UpdateParticipant` call that
    /// pushes replacement grants to a live participant. Same spawn +
    /// permit shape as [`Self::schedule_remote_teardown`]; when no
    /// runtime handle is attached (plain `#[test]` fixtures) the
    /// remote leg silently drops.
    ///
    /// Pushes for the same `(call, identity)` are strictly serialized
    /// through a per-key lock, and each task pushes whatever the
    /// *latest* desired grants are when it acquires that lock rather
    /// than the value it was spawned with. Two grant changes for the
    /// same participant (a batch that revokes then grants voice, two
    /// moderation IQs in a row, a role change racing a config flip)
    /// therefore cannot land on LiveKit out of order and leave publish
    /// enabled after a revoke — the exact state this feature exists to
    /// prevent. A superseded task finds the desired entry already
    /// consumed and exits without a round-trip.
    ///
    /// Serializing on a dedicated per-key lock rather than a
    /// generation counter is deliberate: a counter can only decide
    /// whether to *start* a request, so two in-flight requests still
    /// race on HTTP timing.
    fn schedule_permission_update(
        &self,
        call_id: CallId,
        identity: Identity,
        capabilities: MediaCapabilities,
    ) {
        let Some(runtime) = self.runtime.as_ref() else {
            // No runtime (plain `#[test]` fixtures): the remote leg
            // drops. Do not disturb a durable writer using the shared
            // map from an independently supplied async runtime.
            return;
        };
        let key = (call_id.clone(), identity.clone());
        // Publish the intent before spawning so a task that wins the
        // lock always observes the newest value, even one written after
        // it was spawned.
        self.desired_grants
            .insert(key.clone(), DesiredGrant::Inline(capabilities));
        let lock = self
            .grant_locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let credentials = Arc::clone(&self.credentials);
        let permits = Arc::clone(&self.admin_permits);
        let desired = Arc::clone(&self.desired_grants);
        let locks = Arc::clone(&self.grant_locks);
        let calls = Arc::clone(&self.calls);
        runtime.spawn(async move {
            let serialized = lock.lock().await;
            // Acquire the admin slot BEFORE claiming the intent. Waiting
            // on an exhausted semaphore can take arbitrarily long, and a
            // value claimed beforehand would go stale in our hand: a
            // pending downgrade would be recorded behind our lock while
            // we still held (and would then send) the older
            // publish-enabling grant, briefly restoring publishing for
            // an occupant who has already been devoiced.
            let Ok(mut permit) = Arc::clone(&permits).acquire_owned().await else {
                // Only reachable if `admin_permits` is closed, which
                // nothing does today; reap anyway so no path leaks.
                drop(serialized);
                reap_grant_lock(&locks, &key);
                return;
            };
            // Claim the latest intent. Absent => a task that ran before
            // us already applied it (or the participant was cleared),
            // so there is nothing left to converge.
            let Some(mut capabilities) = take_inline_grant(&desired, &key) else {
                drop(serialized);
                reap_grant_lock(&locks, &key);
                return;
            };
            // A downgrade is a security-relevant convergence, so a
            // transient transport/5xx failure gets bounded retries
            // rather than a single best effort. Widening grants is not
            // retried: failing to restore publish rights is a
            // functional annoyance the next voice change or rejoin
            // fixes, and retrying it could race a fresh downgrade.
            let attempts = if capabilities.is_listen_only() {
                GRANT_DOWNGRADE_ATTEMPTS
            } else {
                1
            };
            let mut applied = false;
            for attempt in 1..=attempts {
                match Arc::clone(&credential_snapshot(&credentials).admin)
                    .update_participant(
                        AdminCallSite::VoiceGrant,
                        &call_id,
                        &identity,
                        capabilities,
                    )
                    .await
                {
                    Ok(()) => {
                        applied = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            call_id = %call_id,
                            identity = %identity.as_livekit_identity(),
                            attempt,
                            attempts,
                            error = %err,
                            // This crate sits below the telemetry crate
                            // (`waddle-xmpp` depends on it, not the
                            // reverse), so this WARN is the alert
                            // signal for a participant whose live
                            // grants no longer match their MUC voice.
                            "LiveKit UpdateParticipant failed; live media grants lag the MUC voice"
                        );
                    }
                }
                if attempt == attempts {
                    break;
                }
                // A fresher intent arrived; adopt it rather than
                // retrying a value we already know is stale.
                if confirmed_grant_pending(&desired, &key) {
                    break;
                }
                if let Some(fresher) = take_inline_grant(&desired, &key) {
                    capabilities = fresher;
                }
                // Release the admin slot across the backoff so a
                // retrying downgrade doesn't hold one of the 32 slots
                // idle during a LiveKit incident.
                drop(permit);
                tokio::time::sleep(GRANT_RETRY_BACKOFF * attempt).await;
                // And again after the sleep: the backoff window is the
                // longest gap in which an intent can overtake us.
                if confirmed_grant_pending(&desired, &key) {
                    break;
                }
                if let Some(fresher) = take_inline_grant(&desired, &key) {
                    capabilities = fresher;
                }
                let Ok(next) = Arc::clone(&permits).acquire_owned().await else {
                    drop(serialized);
                    reap_grant_lock(&locks, &key);
                    return;
                };
                permit = next;
                if confirmed_grant_pending(&desired, &key) {
                    break;
                }
                if let Some(fresher) = take_inline_grant(&desired, &key) {
                    capabilities = fresher;
                }
            }
            // Count the participant by the grant the SFU now holds. A newer
            // intent already queued records its own once it is applied.
            if applied && !desired.contains_key(&key) {
                note_media_access(&calls, &call_id, &identity, capabilities.media_access());
            }
            drop(serialized);
            reap_grant_lock(&locks, &key);
        });
    }

    /// One reconciliation pass against LiveKit's ground truth.
    ///
    /// List active LiveKit rooms, union them with the local registry,
    /// ask who is actually connected (`ListParticipants`), adopt
    /// Waddle-owned occupants missing after a process restart, and sweep any locally
    /// registered identity that LiveKit no longer reports — but only
    /// once that identity has been registered longer than `grace`, so
    /// a participant still ringing/connecting (the registry is
    /// populated at `session-initiate`, before the WebSocket connects)
    /// is never mistaken for a ghost. The returned summary carries the
    /// `(call, identity)` pairs swept so the caller can clear their MUC
    /// Muji presence via the same idempotent path the
    /// `participant_left` webhook uses, plus pass-level counts for
    /// telemetry emitted by `waddle-server`.
    ///
    /// Swept entries are cleared with [`Self::clear_local_state`]
    /// (registry removal + JWT revocation) only — no admin
    /// `RemoveParticipant`/`DeleteRoom` is fired, because LiveKit
    /// already does not have these participants (that is precisely why
    /// they are ghosts), and a room LiveKit reports as gone will lapse
    /// on its own `empty_timeout`.
    ///
    /// A `ListParticipants` failure for a given call (network/5xx) is
    /// logged and that call is skipped this pass — absence cannot be
    /// confirmed, so nothing is swept and the call's absence streaks
    /// are reset. The next pass retries.
    ///
    /// #1127: a single absent observation never sweeps. Each pass a
    /// (grace-aged) participant is absent from `ListParticipants`
    /// bumps its absence streak; the sweep fires only once the streak
    /// reaches [`RECONCILE_ABSENT_PASSES`] — i.e. the participant was
    /// gone across two consecutive passes a full reconcile interval
    /// apart. A LiveKit pod restart therefore cannot mass-terminate
    /// live calls: the first post-restart pass (rooms not found ⇒
    /// empty participant lists) only marks streaks, clients silently
    /// rejoin, and the second pass observes them connected and clears
    /// the streaks.
    async fn reconcile_active_calls_inner(
        &self,
        grace: ChronoDuration,
        includes: &(dyn Fn(&CallId) -> bool + Send + Sync),
    ) -> ReconcilePassSummary {
        let now = Utc::now();
        let bindings_at_start: HashMap<_, _> = self
            .bindings
            .iter()
            .map(|binding| (binding.key().clone(), *binding.value()))
            .collect();
        let binding_is_current =
            |call_id: &CallId| bindings_at_start.get(call_id).copied() == self.binding_id(call_id);
        self.prune_generation_tombstones(now);
        // Snapshot the registry into owned values up front so no
        // DashMap guard is held across the `.await` on the admin call.
        let mut rooms: HashMap<CallId, (Vec<RegistrationSnapshot>, Option<RoomSid>, bool)> = self
            .calls
            .iter()
            .map(|entry| {
                (
                    entry.key().clone(),
                    (
                        entry
                            .value()
                            .participants
                            .iter()
                            .map(|(identity, state)| RegistrationSnapshot {
                                identity: identity.clone(),
                                revision: state.registration_revision,
                            })
                            .collect(),
                        None,
                        true,
                    ),
                )
            })
            .collect();
        // Do not invoke provider routing filters while holding a registry
        // shard guard. A filtered pass must also omit local-only entries.
        rooms.retain(|call_id, _| self.owns_call(call_id) && includes(call_id));
        let mut foreign_rooms_dropped = 0;

        let mut listing_authoritative = true;
        let listing_started_at = Utc::now();
        match self.list_owned_rooms(AdminCallSite::Reconciliation).await {
            Ok((listed, dropped)) => {
                foreign_rooms_dropped += dropped;
                for room in listed {
                    let ListedRoomName::Waddle(call_id) = room.name else {
                        tracing::debug!("SFU reconcile: ignoring non-Waddle LiveKit room name");
                        continue;
                    };
                    if !includes(&call_id) {
                        continue;
                    }
                    let _binding_guard = self
                        .binding_changes
                        .lock()
                        .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                    if !binding_is_current(&call_id) {
                        continue;
                    }
                    if self.binding_id(&call_id).is_none() {
                        if let Some(listed_room_sid) = room.sid.as_ref() {
                            self.rotate_room_incarnation_from_listing(
                                &call_id,
                                listed_room_sid,
                                listing_started_at,
                            );
                        }
                    }
                    rooms
                        .entry(call_id)
                        .and_modify(|(_, listed_sid, _)| {
                            if listed_sid.is_none() {
                                listed_sid.clone_from(&room.sid);
                            }
                        })
                        .or_insert_with(|| (Vec::new(), room.sid, false));
                }
            }
            Err(error) => {
                listing_authoritative = false;
                tracing::warn!(
                    error = %error,
                    "SFU reconcile: ListRooms failed; continuing with registry rooms only"
                );
            }
        }

        let rooms_examined = rooms.len() as u64;
        let probes = stream::iter(rooms.into_iter().map(
            |(call_id, (registered, listed_room_sid, was_registered))| async move {
                let occupancy = self
                    .admin()
                    .room_occupancy(AdminCallSite::Reconciliation, &call_id)
                    .await;
                (
                    call_id,
                    registered,
                    listed_room_sid,
                    was_registered,
                    occupancy,
                )
            },
        ))
        .buffer_unordered(RECONCILE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

        let mut swept = Vec::new();
        let mut rooms_adopted = 0_u64;
        let mut occupancy_failures = 0_u64;
        let mut swept_rooms = HashSet::new();
        for (call_id, registered, listed_room_sid, was_registered, occupancy) in probes {
            if !includes(&call_id) {
                continue;
            }
            // Ghost detection reasons only about participants we
            // minted; a foreign participant (recorder, SIP) is by
            // definition not one of our registry entries.
            let live = match occupancy {
                Ok(occupancy) => occupancy
                    .waddle
                    .into_iter()
                    .filter(|participant| {
                        participant.binding_id == bindings_at_start.get(&call_id).copied()
                    })
                    .collect::<Vec<_>>(),
                Err(err) => {
                    occupancy_failures += 1;
                    tracing::warn!(
                        call_id = %call_id,
                        error = %err,
                        "SFU reconcile: ListParticipants failed; skipping this call this pass"
                    );
                    // Absence cannot be confirmed this pass, so the
                    // streaks accumulated so far are no longer
                    // "consecutive" — reset them (#1127) rather than
                    // let a failed pass count towards the sweep.
                    for RegistrationSnapshot { identity, .. } in registered {
                        self.absent_streak.remove(&(call_id.clone(), identity));
                    }
                    continue;
                }
            };
            // Sid rotation for registered rooms is handled once per
            // pass by `rotate_room_incarnation_from_listing` (called
            // on the listing before per-room probes), so by this
            // point `entry.room_sid` already matches the listed sid.
            let bound_room_sid = if bindings_at_start.contains_key(&call_id) && !live.is_empty() {
                match self
                    .admin()
                    .lookup_room(AdminCallSite::Reconciliation, &call_id)
                    .await
                {
                    Ok(Some(room)) if room.sid == listed_room_sid => room.sid,
                    _ => continue,
                }
            } else {
                None
            };
            if !includes(&call_id) {
                continue;
            }
            let registered = if was_registered {
                let _binding_guard = self
                    .binding_changes
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                if !binding_is_current(&call_id) {
                    continue;
                }
                if let Some(sid) = bound_room_sid.as_ref() {
                    self.rotate_room_incarnation_from_listing(&call_id, sid, listing_started_at);
                }
                let merged = self.merge_live_identities(&call_id, &live, now, listing_started_at);
                if merged > 0 {
                    tracing::info!(
                        call_id = %call_id,
                        merged,
                        "SFU reconcile: merged live LiveKit identities missing from the \
                         partially restored call entry"
                    );
                }
                registered
            } else {
                // Revalidate the room sid at adoption time (#1612 review
                // round 13): the original room can finish and a same-name
                // successor start between the pass's `ListRooms` and this
                // occupancy probe, and adopting the successor's occupants
                // under the predecessor's sid poisons the fence — a
                // delayed old `room_finished` would then clear the live
                // call. A fresh single listing is acceptable here: this
                // path only runs for registry-vacant (restart) rooms. On
                // listing failure adopt sid-less; later observations
                // teach the current sid under the usual gates. Count drops
                // only in the initial inventory, not on each SID revalidation.
                let adoption_room_sid =
                    match self.list_owned_rooms(AdminCallSite::Reconciliation).await {
                        Ok((rooms, _)) => rooms
                            .into_iter()
                            .find(|room| room.name.as_waddle() == Some(&call_id))
                            .and_then(|room| room.sid),
                        Err(error) => {
                            tracing::warn!(
                                call_id = %call_id,
                                %error,
                                "SFU reconcile: sid revalidation listing failed; adopting sid-less"
                            );
                            None
                        }
                    };
                if !includes(&call_id) {
                    continue;
                }
                let _binding_guard = self
                    .binding_changes
                    .lock()
                    .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
                if !binding_is_current(&call_id) {
                    continue;
                }
                if bindings_at_start.contains_key(&call_id) && adoption_room_sid != bound_room_sid {
                    continue;
                }
                if adoption_room_sid != listed_room_sid {
                    tracing::info!(
                        call_id = %call_id,
                        "SFU reconcile: room sid changed between listing and occupancy probe; \
                         adopting with the revalidated sid"
                    );
                }
                if self.adopt_discovered_call(&call_id, adoption_room_sid, &live, now) {
                    rooms_adopted += 1;
                    tracing::info!(
                        call_id = %call_id,
                        participants = live.len(),
                        "SFU reconcile: adopted active LiveKit room missing from local registry"
                    );
                }
                // Every adopted participant was present in this probe. Only
                // pre-probe registrations can have a confirmed absence.
                Vec::new()
            };
            let _binding_guard = self
                .binding_changes
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            if !binding_is_current(&call_id) {
                continue;
            }
            let live_set: HashSet<Identity> = live
                .iter()
                .map(|participant| participant.identity.clone())
                .collect();

            for RegistrationSnapshot { identity, revision } in registered {
                let key = (call_id.clone(), identity.clone());
                if live_set.contains(&identity) {
                    // Genuinely connected — not a ghost. Clear any
                    // absence streak from a transient not-found
                    // observation (e.g. a LiveKit restart).
                    self.absent_streak.remove(&key);
                    continue;
                }
                // Absent from LiveKit. Only count the observation once
                // past the grace window; a freshly-registered
                // participant may simply not have finished connecting.
                let aged_out = self
                    .registered_at
                    .get(&key)
                    .map(|entry| now - *entry.value() >= grace)
                    // No timestamp recorded (e.g. an entry registered
                    // before this field existed) → treat as eligible.
                    .unwrap_or(true);
                if !aged_out {
                    continue;
                }
                // #1127: require the absence to persist across
                // RECONCILE_ABSENT_PASSES consecutive passes before
                // sweeping. Room-not-found (empty list) right after a
                // LiveKit restart is indistinguishable from a real
                // departure on one observation — the second pass
                // disambiguates, because reconnected clients are
                // reported again while genuinely departed ones stay
                // absent.
                let streak = {
                    let mut entry = self.absent_streak.entry(key.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if streak < RECONCILE_ABSENT_PASSES {
                    tracing::debug!(
                        call_id = %call_id,
                        identity = %identity.as_livekit_identity(),
                        streak,
                        "SFU reconcile: participant absent; awaiting a confirming pass"
                    );
                    continue;
                }
                let outcome = self.clear_local_state(
                    &call_id,
                    &identity,
                    None,
                    SessionGate::Registration(revision),
                );
                if let ClearDisposition::Cleared(ClearOutcome {
                    was_present: true, ..
                }) = outcome
                {
                    tracing::info!(
                        call_id = %call_id,
                        identity = %identity.as_livekit_identity(),
                        "SFU reconcile: swept ghost participant LiveKit no longer reports"
                    );
                    swept_rooms.insert(call_id.clone());
                    swept.push((call_id.clone(), identity.clone()));
                }
            }
        }
        swept.sort_by(|left, right| {
            left.0.as_str().cmp(right.0.as_str()).then_with(|| {
                left.1
                    .as_livekit_identity()
                    .cmp(&right.1.as_livekit_identity())
            })
        });
        let summary = ReconcilePassSummary {
            swept,
            rooms_examined,
            rooms_adopted,
            rooms_swept: swept_rooms.len() as u64,
            occupancy_failures,
            foreign_rooms_dropped,
        };
        // The startup fence (missing-entry arm of the teardown guard)
        // may only open after an AUTHORITATIVE pass: the listing
        // succeeded and every occupancy probe answered. A degraded
        // pass has not obtained the SID/generation inventory the
        // fence exists to wait for (#1449 codex round 3).
        if listing_authoritative && occupancy_failures == 0 {
            self.reconcile_pass_completed.store(true, Ordering::Release);
        }
        summary
    }
}

impl crate::SfuReconciler for LiveKitSfu {
    fn live_participants<'a>(&'a self, call_id: &'a CallId) -> LiveParticipantsFuture<'a> {
        let binding_id = self.binding_id(call_id);
        Box::pin(async move {
            match self
                .admin()
                .room_occupancy(AdminCallSite::Reconciliation, call_id)
                .await
            {
                Ok(occupancy) if self.binding_id(call_id) == binding_id => Some(
                    occupancy
                        .waddle
                        .into_iter()
                        .filter(|participant| participant.binding_id == binding_id)
                        .map(|participant| participant.identity)
                        .collect(),
                ),
                Ok(_) => None,
                Err(error) => {
                    // `None`, never an empty vec: an outage must not be
                    // mistaken for "nobody is connected", which would
                    // silently disable the caller's convergence. WARN
                    // because that convergence is the stale-token
                    // backstop — this crate sits below the telemetry
                    // crate, so the log is the alert signal.
                    tracing::warn!(
                        call_id = %call_id,
                        error = %error,
                        "LiveKit ListParticipants failed; cannot confirm live participants, \
                         so voice-grant convergence is skipped for this call this pass"
                    );
                    None
                }
            }
        })
    }

    fn reconcile_active_calls(&self, grace: ChronoDuration) -> ReconcileFuture<'_> {
        Box::pin(async move { self.reconcile_active_calls_inner(grace, &|_| true).await })
    }

    fn reconcile_active_calls_matching<'a>(
        &'a self,
        grace: ChronoDuration,
        includes: Arc<dyn Fn(&CallId) -> bool + Send + Sync>,
    ) -> ReconcileFuture<'a> {
        Box::pin(async move {
            self.reconcile_active_calls_inner(grace, includes.as_ref())
                .await
        })
    }
}

impl SfuService for LiveKitSfu {
    fn companion_ready(&self, _account: &jid::BareJid, companion: crate::Companion) -> bool {
        self.companions.ready(companion)
    }

    fn call_binding_id(&self, call_id: &CallId) -> Option<CallBindingId> {
        self.binding_id(call_id)
    }

    fn project_call_binding(&self, call_id: &CallId, binding_id: CallBindingId) {
        let _guard = self
            .binding_changes
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if let Some(previous) = self.binding_id(call_id) {
            if previous == binding_id {
                return;
            }
            self.revocation_reporter.release(previous);
        }
        self.clear_incarnation_state(call_id);
        self.bindings.insert(call_id.clone(), binding_id);
    }

    fn release_call_binding(&self, call_id: &CallId, binding_id: CallBindingId) {
        let _guard = self
            .binding_changes
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.binding_id(call_id) != Some(binding_id) {
            return;
        }
        self.clear_incarnation_state(call_id);
        self.revocation_reporter.release(binding_id);
        self.bindings.remove(call_id);
    }

    fn pending_media_retirements(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        self.teardown_reporter
            .pending_media_retirements(call_id, identity)
    }

    fn pending_participant_removals(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        self.teardown_reporter
            .pending_participant_removals(call_id, identity)
    }

    fn acknowledge_media_retirement(&self, receipt: &PendingMediaRetirement) {
        self.teardown_reporter.acknowledge_media_retirement(receipt);
    }

    fn active_calls(&self) -> Vec<CallId> {
        self.calls
            .iter()
            .filter(|entry| !entry.participants.is_empty())
            .map(|entry| entry.key().clone())
            .collect()
    }

    fn issue_join_token(
        &self,
        grant: &MintGrant,
        capabilities: MediaCapabilities,
    ) -> Result<JoinToken, SfuError> {
        let (call_id, identity) = (grant.call_id(), grant.identity());
        let binding_id = self.binding_id(call_id);
        let token = self.mint_participant_token(grant, capabilities, None, binding_id)?;
        // Track the (jti, exp) pair against `(call, identity)` so a
        // subsequent unregister revokes every JWT this participant
        // ever held for the call. Bound active history; revoke FIFO evictions
        // until expiry rather than forgetting still-valid credentials.
        let mut entry = self
            .issued
            .entry((call_id.clone(), identity.clone()))
            .or_default();
        self.clear_unbound_revocation_eject(call_id, identity);
        let minted_at = Utc::now();
        self.last_minted_at
            .insert((call_id.clone(), identity.clone()), minted_at);
        let mut protected_from_empty_bucket_eject = false;
        if let Some(mut call_entry) = self.calls.get_mut(call_id) {
            if let Some(participant) = call_entry.participants.get_mut(identity) {
                participant.advance_registration_revision();
                participant.signaling_revision = participant.registration_revision;
                protected_from_empty_bucket_eject = participant.registered_without_mint;
                participant.registered_without_mint = false;
                participant.note_media_access(capabilities.media_access(), minted_at);
            }
        }
        while entry.len() >= MAX_ISSUED_PER_PARTICIPANT {
            let evicted = entry.remove(0);
            self.retire_issued_credential(call_id, identity, evicted);
        }
        entry.push(IssuedJti {
            jti: token.jti.clone(),
            exp: token.expires_at,
            binding_id,
            protected_from_empty_bucket_eject,
            minted_at,
            occupant_session: None,
        });
        drop(entry);
        self.sweep_expired_revoked(Utc::now());
        Ok(token)
    }

    fn prepare_participant_registration<'a>(
        &'a self,
        call_id: &'a CallId,
        identity: &'a Identity,
    ) -> crate::ParticipantPreparationFuture<'a> {
        Box::pin(self.prepare_registration(call_id, identity))
    }

    fn participant_registration_expectation(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<ParticipantRegistrationExpectation> {
        let revision = self.calls.get(call_id).and_then(|entry| {
            entry
                .participants
                .get(identity)
                .map(|participant| participant.registration_revision)
        });
        Some(ParticipantRegistrationExpectation {
            revision,
            publication_revision: uuid::Uuid::new_v4(),
            call_binding_id: self.binding_id(call_id),
        })
    }

    fn issue_join_token_with_session(
        &self,
        grant: &MintGrant,
        capabilities: MediaCapabilities,
        publication: SessionPublication<'_>,
    ) -> Result<Option<JoinToken>, SfuError> {
        let (call_id, identity) = (grant.call_id(), grant.identity());
        let SessionPublication {
            session,
            occupant,
            expected,
        } = publication;
        // JWT construction is side-effect free; publish it only after CAS.
        let token = self.mint_participant_token(
            grant,
            capabilities,
            Some(occupant),
            expected.call_binding_id,
        )?;
        let registered = self.register_participant_with_binding(
            call_id,
            identity,
            Some(session),
            Some(occupant),
            Some((&token, expected)),
        );
        if registered {
            note_media_access(&self.calls, call_id, identity, capabilities.media_access());
        }
        Ok(registered.then_some(token))
    }

    fn issue_turn_credentials(&self, identity: &Identity) -> Result<TurnCredential, SfuError> {
        Ok(self.issue_turn_credentials_with_endpoint(identity)?.0)
    }

    fn issue_turn_credentials_with_endpoint(
        &self,
        identity: &Identity,
    ) -> Result<(TurnCredential, Option<crate::TurnEndpoint>), SfuError> {
        let credentials = credential_snapshot(&self.credentials);
        let config = &credentials.config;
        let credential =
            mint_turn_credential(&config.turn_shared_secret, identity, config.turn_ttl)?;
        Ok((
            credential,
            Some(crate::TurnEndpoint {
                host: config.turn_host.clone(),
                tls_port: config.turn_tls_port,
                udp_port: config.turn_udp_port,
            }),
        ))
    }

    fn rollback_participant_registration(
        &self,
        call_id: &CallId,
        identity: &Identity,
        expected: ParticipantRegistrationExpectation,
    ) -> SessionScopedTeardown {
        if expected.call_binding_id != self.binding_id(call_id) {
            return SessionScopedTeardown::SessionMismatch;
        }
        self.unregister_participant_gated(
            call_id,
            identity,
            None,
            SessionGate::Registration(expected.publication_revision),
            None,
        )
    }

    fn register_call_participant(&self, call_id: &CallId, identity: &Identity) {
        self.register_participant_with_binding(call_id, identity, None, None, None);
    }

    fn register_call_participant_with_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
        session: &SessionBinding,
        occupant: OccupancySessionGeneration,
    ) {
        self.register_participant_with_binding(
            call_id,
            identity,
            Some(session),
            Some(occupant),
            None,
        );
    }

    fn register_call_participant_observed(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: &ObservedCallSids,
    ) -> SidObservationDisposition {
        if self.binding_id(call_id) != observed_sids.binding_id {
            return SidObservationDisposition::StaleSid;
        }
        let now = Utc::now();
        match self.calls.entry(call_id.clone()) {
            dashmap::Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                match Self::guard_and_learn_observed_sids(
                    call_id,
                    identity,
                    entry,
                    Some(observed_sids),
                    SidObservationDirection::Join,
                    now,
                    SessionGate::Any,
                ) {
                    SidGuardDisposition::Applied { .. } => {}
                    SidGuardDisposition::RoomRotationPending => {
                        return SidObservationDisposition::RoomRotationPending;
                    }
                    SidGuardDisposition::StaleSid => {
                        drop(occupied);
                        return SidObservationDisposition::StaleSid;
                    }
                }
                if entry.participants.is_empty() {
                    entry.generation =
                        self.next_call_generation(call_id, entry.generation.as_u64());
                    // Observed reuse of a temporarily-empty entry is a
                    // new incarnation exactly like the Jingle-register
                    // arm: refresh the freshness stamps, or an
                    // in-flight listing of the previous room passes the
                    // `created_at` gate and rotates the fresh room sid
                    // backward (#1612 review round 12).
                    entry.created_at = now;
                    entry.room_sid = None;
                    entry.room_sid_observed_at = None;
                }
                entry
                    .participants
                    .entry(identity.clone())
                    .or_insert_with(|| ParticipantState::observed(now, observed_sids));
                if entry.room_sid.is_none() {
                    entry.room_sid.clone_from(&observed_sids.room_sid);
                    if observed_sids.room_sid.is_some() {
                        entry.room_sid_observed_at = Some(now);
                    }
                }
            }
            dashmap::Entry::Vacant(vacant) => {
                let generation = self.next_call_generation(call_id, 0);
                let mut participants = HashMap::new();
                participants.insert(
                    identity.clone(),
                    ParticipantState::observed(now, observed_sids),
                );
                vacant.insert(CallEntry {
                    binding_id: self.binding_id(call_id),
                    generation,
                    created_at: now,
                    room_sid_observed_at: observed_sids.room_sid.as_ref().map(|_| now),
                    room_sid: observed_sids.room_sid.clone(),
                    participants,
                });
            }
        }
        self.registered_at
            .insert((call_id.clone(), identity.clone()), now);
        self.absent_streak
            .remove(&(call_id.clone(), identity.clone()));
        self.schedule_pending_revocation_eject_if_needed(call_id, identity);
        SidObservationDisposition::Applied
    }

    fn direct_call_parties(&self, call_id: &CallId) -> Vec<Identity> {
        let Some(entry) = self.calls.get(call_id) else {
            return Vec::new();
        };
        let reports = self
            .teardown_reporter
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        entry
            .participants
            .iter()
            .filter(|(_, state)| {
                !reports.departures.keys().any(|(intent, revision)| {
                    &intent.call_id == call_id && *revision == Some(state.signaling_revision)
                })
            })
            .map(|(identity, _)| identity.clone())
            .collect()
    }

    fn may_join_media(&self, call_id: &CallId, identity: &Identity) -> bool {
        self.direct_call_parties(call_id).contains(identity)
            && (self.participant_last_minted_at(call_id, identity).is_some()
                || self.calls.get(call_id).is_some_and(|entry| {
                    entry
                        .participants
                        .get(identity)
                        .is_some_and(|participant| participant.participant_sid.is_some())
                }))
    }

    fn has_joined(
        &self,
        call_id: &CallId,
        identity: &Identity,
        occupant: OccupancySessionGeneration,
    ) -> bool {
        self.calls.get(call_id).is_some_and(|entry| {
            entry.participants.get(identity).is_some_and(|participant| {
                participant.participant_sid.is_some()
                    && participant
                        .media_generation
                        .or(participant.occupant_session)
                        .is_none_or(|bound| bound == occupant)
            })
        })
    }

    fn has_call_participant(&self, call_id: &CallId, identity: &Identity) -> bool {
        self.calls
            .get(call_id)
            .is_some_and(|entry| entry.participants.contains_key(identity))
    }

    fn participant_session_binding(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<SessionBinding> {
        self.calls.get(call_id).and_then(|entry| {
            entry
                .participants
                .get(identity)
                .and_then(|participant| participant.session.clone())
        })
    }

    fn participant_occupant_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<OccupancySessionGeneration> {
        self.calls.get(call_id).and_then(|entry| {
            entry
                .participants
                .get(identity)
                .and_then(|participant| participant.occupant_session)
        })
    }

    fn participant_registered_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        if !self.has_call_participant(call_id, identity) {
            return None;
        }
        self.calls.get(call_id).and_then(|entry| {
            entry
                .participants
                .get(identity)
                .map(|participant| participant.first_registered_at)
        })
    }

    fn participant_last_minted_at(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Option<DateTime<Utc>> {
        if !self.has_call_participant(call_id, identity) {
            return None;
        }
        self.last_minted_at
            .get(&(call_id.clone(), identity.clone()))
            .map(|entry| *entry.value())
    }

    fn revoke_issued_token(&self, call_id: &CallId, identity: &Identity, jti: &Jti) {
        self.revoke_credential(call_id, identity, jti);
    }

    fn stage_departed_credential_revocation(
        &self,
        call_id: &CallId,
        binding_id: CallBindingId,
        identity: &Identity,
        jti_hash: &JtiHash,
        observed_at: DateTime<Utc>,
    ) {
        self.stage_departed_credential(call_id, binding_id, identity, jti_hash, observed_at);
    }

    fn wait_for_revocation_persistence(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        self.revocation_reporter
            .wait(self.binding_id(call_id), identity)
    }

    fn unregister_call_participant(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        match self.unregister_participant_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Any,
            None,
        ) {
            SessionScopedTeardown::Applied(disposition) => disposition,
            // Unreachable with `SessionGate::Any`; degrade to the
            // same no-op disposition an unknown identity gets.
            SessionScopedTeardown::SessionMismatch => {
                TeardownDisposition::Applied(CallState::Active { remaining: 0 })
            }
        }
    }

    fn unregister_call_participant_for_removal(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        cause: ParticipantRemovalCause,
    ) -> TeardownDisposition {
        match self.unregister_participant_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Tracked,
            Some(cause),
        ) {
            SessionScopedTeardown::Applied(disposition) => disposition,
            SessionScopedTeardown::SessionMismatch => TeardownDisposition::UntrackedParticipant,
        }
    }

    fn unregister_call_participant_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: Option<&SessionBinding>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        self.unregister_participant_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Presented(presented),
            None,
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
        self.unregister_participant_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Occupant {
                presented,
                unbound,
                sid,
            },
            None,
        )
    }

    fn note_participant_left(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition {
        match self.note_participant_left_gated(call_id, identity, observed_sids, SessionGate::Any) {
            SessionScopedTeardown::Applied(disposition) => disposition,
            // Unreachable with `SessionGate::Any`; degrade to the
            // same no-op disposition an unknown identity gets.
            SessionScopedTeardown::SessionMismatch => {
                TeardownDisposition::Applied(CallState::Active { remaining: 0 })
            }
        }
    }

    fn note_participant_left_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: Option<&SessionBinding>,
    ) -> SessionScopedTeardown {
        self.note_participant_left_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Presented(presented),
        )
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
        self.note_participant_left_gated(
            call_id,
            identity,
            observed_sids,
            SessionGate::Occupant {
                presented,
                unbound,
                sid,
            },
        )
    }

    fn observe_call_participant_sids(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        direction: SidObservationDirection,
    ) -> SidObservationDisposition {
        if observed_sids.is_some_and(|observed| observed.binding_id != self.binding_id(call_id)) {
            return SidObservationDisposition::StaleSid;
        }
        let Some(mut entry) = self.calls.get_mut(call_id) else {
            return SidObservationDisposition::Applied;
        };
        if !entry.participants.contains_key(identity) {
            return SidObservationDisposition::Applied;
        }
        let now = Utc::now();
        let disposition = match Self::guard_and_learn_observed_sids(
            call_id,
            identity,
            entry.value_mut(),
            observed_sids,
            direction,
            now,
            SessionGate::Any,
        ) {
            SidGuardDisposition::Applied {
                participant_rejoined,
            } => {
                if participant_rejoined {
                    self.registered_at
                        .insert((call_id.clone(), identity.clone()), now);
                    self.absent_streak
                        .remove(&(call_id.clone(), identity.clone()));
                }
                SidObservationDisposition::Applied
            }
            SidGuardDisposition::RoomRotationPending => {
                SidObservationDisposition::RoomRotationPending
            }
            SidGuardDisposition::StaleSid => SidObservationDisposition::StaleSid,
        };
        drop(entry);
        if matches!(disposition, SidObservationDisposition::Applied) {
            self.schedule_pending_revocation_eject_if_needed(call_id, identity);
        }
        disposition
    }

    fn update_participant_capabilities(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    ) {
        // Deliberately NOT gated on local registration — see the
        // trait doc. LiveKit may hold a participant our per-process
        // registry lost (reconnect after `participant_left`, actor
        // migration, reconcile sweep); skipping the push for them
        // would let a de-voiced occupant keep publishing. A
        // participant LiveKit doesn't know resolves to Twirp
        // `not_found`, which the admin client maps to success.
        if capabilities.is_listen_only() {
            self.revoke_issued_tokens(call_id, identity);
        }
        self.schedule_permission_update(call_id.clone(), identity.clone(), capabilities);
    }

    fn is_revoked(&self, jti: &Jti) -> bool {
        // Lazy sweep on the read path: an entry past its `exp` is
        // by definition unusable and so reads as not-revoked. Drop
        // it from the map so memory doesn't grow on every check.
        if let Some(entry) = self.revoked.get(jti) {
            let exp = *entry.value();
            drop(entry);
            if Utc::now() >= exp {
                self.revoked.remove(jti);
                return false;
            }
            return true;
        }
        false
    }

    fn webhook_signer(&self, issuer: &crate::ApiKey) -> Option<crate::WebhookSigner> {
        let credentials = credential_snapshot(&self.credentials);
        let config = &credentials.config;
        (config.webhook_issuer().as_str() == issuer.as_str()).then(|| crate::WebhookSigner {
            secret: config.webhook_secret.clone(),
            scope: self.tenant_scope.clone(),
            endpoint: config.ws_url.clone(),
        })
    }

    fn webhook_secret_for_room(&self, _owner: Option<&crate::CallRoomOwner>) -> Option<ApiSecret> {
        Some(self.webhook_secret())
    }

    fn turn_endpoint(&self, _identity: &Identity) -> Option<crate::TurnEndpoint> {
        let credentials = credential_snapshot(&self.credentials);
        Some(crate::TurnEndpoint {
            host: credentials.config.turn_host.clone(),
            tls_port: credentials.config.turn_tls_port,
            udp_port: credentials.config.turn_udp_port,
        })
    }

    fn participants_for_call(&self, call_id: &CallId) -> Vec<Identity> {
        self.calls
            .get(call_id)
            .map(|entry| entry.participants.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn media_access_counts(&self, call_id: &CallId) -> MediaAccessCounts {
        let Some(entry) = self.calls.get(call_id) else {
            return MediaAccessCounts::default();
        };
        let viewers = entry
            .participants
            .values()
            .filter(|participant| participant.media_access == Some(MediaAccess::Viewer))
            .count();
        MediaAccessCounts {
            publishers: entry.participants.len() - viewers,
            viewers,
        }
    }
}

#[cfg(test)]
mod tests;
