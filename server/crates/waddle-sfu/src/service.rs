//! Implementation behind the parent module facade.

use super::ApiSecret;
use super::Future;
use super::JtiHash;
use super::OccupancySessionGeneration;
use super::Pin;
use super::SfuError;
use super::{
    CallBindingId, CallId, CallTeardownIntentLite, Identity, MediaAccessCounts, MediaCapabilities,
    ObservedCallSids, ParticipantRemovalCause, SessionBinding, SessionScopedTeardown,
    SidObservationDirection, SidObservationDisposition, TeardownDisposition,
};
use super::{JoinToken, Jti, MintGrant};
use super::{TurnCredential, TurnEndpoint};
use chrono::{DateTime, Utc};
use jid::BareJid;

/// Abstract SFU service consumed by the XMPP layer.
///
/// Stateless operations ([`Self::issue_join_token`],
/// [`Self::issue_turn_credentials`]) are sync because they are
/// CPU-only. Stateful operations
/// ([`Self::register_call_participant`] /
/// [`Self::unregister_call_participant`]) update an in-memory call
/// registry used for MUC focus accounting.
/// What an occupant-scoped teardown does with a registration that carries
/// NO occupant generation (webhook/probe-restored after a process restart,
/// or a 1:1 registration) — see
/// [`SfuService::unregister_call_participant_if_occupant_matches`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnboundOccupantPolicy {
    /// The departure is confirmed by the room actor or requested by the live
    /// connection: an unbound registration belongs to nobody else provable,
    /// so tear it down (the pre-#1703 behaviour for restored registrations).
    TearDown,
    /// Unconfirmed cleanup (`Superseded`, `NotOccupant`, redrives): an
    /// unbound registration may be a restored live replacement — keep it.
    Keep,
}

/// The Jingle-sid evidence a Muji teardown presents alongside its occupancy
/// generation (#1608 + #1703).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidEvidence<'a> {
    /// Connection teardown (disconnect, SM expiry, explicit leave): no
    /// signaling sid is involved, only the occupancy generation is checked.
    NotSignaling,
    /// A signaling stanza presented this sid (`None` = a sid that could not
    /// become a binding): a registration bound to a sid must match it
    /// exactly; an unbound one accepts any.
    Presented(Option<&'a SessionBinding>),
}

impl SidEvidence<'_> {
    pub(crate) fn accepts(self, bound: Option<&SessionBinding>) -> bool {
        match (self, bound) {
            (Self::NotSignaling, _) | (_, None) => true,
            (Self::Presented(presented), Some(bound)) => presented == Some(bound),
        }
    }
}

/// Exact SFU participant registration observed before asynchronous MUC authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParticipantRegistrationExpectation {
    pub(crate) revision: Option<uuid::Uuid>,
    pub(crate) publication_revision: uuid::Uuid,
    /// Durable call incarnation observed by the routing adapter, distinct
    /// from the provider's own participant-revision fence.
    pub(crate) call_binding_id: Option<CallBindingId>,
}

impl ParticipantRegistrationExpectation {
    /// An explicitly observed absence, distinct from an unbound participant.
    /// Adapters should capture the current value through the SFU service.
    pub fn absent() -> Self {
        Self {
            revision: None,
            publication_revision: uuid::Uuid::new_v4(),
            call_binding_id: None,
        }
    }
}

/// An exact media retirement or removal obligation that has not yet completed
/// durable persistence.
/// The opaque receipt prevents an older persistence acknowledgement from
/// removing a newer report of the same intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMediaRetirement {
    pub intent: CallTeardownIntentLite,
    pub(crate) receipt_id: uuid::Uuid,
}

/// Why a bounded provider preparation could not establish a publishable fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParticipantPreparationError {
    #[error("media provider unavailable")]
    ProviderUnavailable,
    #[error("media observation changed during preparation")]
    ObservationChanged,
    #[error("signaling registration was superseded")]
    Superseded,
    #[error("media preparation context unavailable")]
    ContextUnavailable,
}

/// The session-bound publication that [`SfuService::issue_join_token_with_session`]
/// commits only if `expected` still matches.
#[derive(Debug, Clone, Copy)]
pub struct SessionPublication<'a> {
    pub session: &'a SessionBinding,
    pub occupant: OccupancySessionGeneration,
    pub expected: ParticipantRegistrationExpectation,
}

pub trait SfuService: Send + Sync + 'static {
    /// The durable binding currently projected for a call, if any.
    fn call_binding_id(&self, _call_id: &CallId) -> Option<CallBindingId> {
        None
    }

    /// Install the authoritative durable incarnation before using this provider.
    fn project_call_binding(&self, _call_id: &CallId, _binding_id: CallBindingId) {}

    /// Clear only the exact ended incarnation, never a replacement.
    fn release_call_binding(&self, _call_id: &CallId, _binding_id: CallBindingId) {}

    /// Snapshot unpersisted takeover obligations, including work currently
    /// being persisted by a background sink. Reading never consumes them.
    fn pending_media_retirements(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        Vec::new()
    }

    /// Snapshot explicit authorization removals not yet durably persisted.
    /// A room-effect producer retains its source row until these exact
    /// receipts have committed.
    fn pending_participant_removals(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Vec<PendingMediaRetirement> {
        Vec::new()
    }

    /// Acknowledge only after this exact receipt's intent has committed to
    /// durable storage. Acknowledging a superseded receipt is a no-op.
    fn acknowledge_media_retirement(&self, _receipt: &PendingMediaRetirement) {}

    /// Mint a short-lived LiveKit join JWT for the identity and call the
    /// tenant check admitted, with the given media capabilities. The token's
    /// lifetime is the shorter of the grant's cap and the SFU's own. The
    /// returned token carries the LiveKit websocket URL, the room name, and
    /// an expiry timestamp so callers can refresh proactively.
    fn issue_join_token(
        &self,
        grant: &MintGrant,
        capabilities: MediaCapabilities,
    ) -> Result<JoinToken, SfuError>;

    /// Calls that currently have a registered participant. Per-tenant room
    /// limits count these. An implementation without a registry reports none.
    fn active_calls(&self) -> Vec<CallId> {
        Vec::new()
    }

    /// Capture participant registration atomically before awaiting authorization.
    /// `None` means the implementation cannot supply this fence; an observed
    /// absence is `Some(ParticipantRegistrationExpectation::absent())`.
    fn participant_registration_expectation(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Option<ParticipantRegistrationExpectation> {
        None
    }

    /// Recover provider media before asynchronous Muji authorization. The
    /// returned expectation fences both that observation and token publication.
    /// Retry one transient failure without adopting a newer signaling request.
    /// Exhaustion or supersession returns a typed error before publication.
    fn prepare_participant_registration<'a>(
        &'a self,
        call_id: &'a CallId,
        identity: &'a Identity,
    ) -> ParticipantPreparationFuture<'a> {
        let expected = self.participant_registration_expectation(call_id, identity);
        Box::pin(async move { expected.ok_or(ParticipantPreparationError::ContextUnavailable) })
    }

    /// Publish a join token and signaling registration only if the exact
    /// registration still matches the value read before MUC authorization. The
    /// comparison, token tracking and registration must share one critical
    /// section. A mismatch returns `None` without changing any authority.
    /// Implementations without this atomic operation fail closed.
    fn issue_join_token_with_session(
        &self,
        _grant: &MintGrant,
        _capabilities: MediaCapabilities,
        _publication: SessionPublication<'_>,
    ) -> Result<Option<JoinToken>, SfuError> {
        Ok(None)
    }

    /// Undo only the successful publication associated with this expectation.
    /// Compare its publication revision under the same guard as removal;
    /// a newer observation or registration must retain all authority.
    fn rollback_participant_registration(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
        _expected: ParticipantRegistrationExpectation,
    ) -> SessionScopedTeardown {
        SessionScopedTeardown::SessionMismatch
    }

    /// Mint a short-lived TURN credential pair for `identity`.
    /// Credentials are HMAC-SHA1 over `<expiry_unix>:<identity>` per
    /// the time-limited-credentials draft that LiveKit's coturn
    /// configuration follows.
    fn issue_turn_credentials(&self, identity: &Identity) -> Result<TurnCredential, SfuError>;

    /// Mint credentials and report the endpoint from the same provider
    /// snapshot. Rotatable implementations must not return a credential
    /// signed for an old relay alongside a newly configured relay address.
    fn issue_turn_credentials_with_endpoint(
        &self,
        identity: &Identity,
    ) -> Result<(TurnCredential, Option<TurnEndpoint>), SfuError> {
        Ok((
            self.issue_turn_credentials(identity)?,
            self.turn_endpoint(identity),
        ))
    }

    /// Record that `identity` has joined `call_id`. Idempotent within
    /// one call generation: a repeat join is a no-op.
    fn register_call_participant(&self, call_id: &CallId, identity: &Identity);

    /// Register a participant learned from an authoritative
    /// `participant_joined` webhook and atomically learn its observed
    /// room/participant SIDs. Unlike token issuance, this only restores
    /// local bookkeeping after a process restart.
    ///
    /// If an existing call entry has a conflicting room SID, the event
    /// MUST return [`SidObservationDisposition::RoomRotationPending`]
    /// without mutation. The webhook can then be redelivered after an
    /// authoritative room listing rotates the stored incarnation.
    fn register_call_participant_observed(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: &ObservedCallSids,
    ) -> SidObservationDisposition;

    /// Return whether `identity` is currently registered in
    /// `call_id`. Call teardown uses this as the authorization check
    /// before revoking any other participant's token state.
    fn has_call_participant(&self, call_id: &CallId, identity: &Identity) -> bool;

    /// Whether the SFU has shown `identity` connected to `call_id` for the
    /// occupancy `occupant`. A participant the service only accepted, or
    /// gave a join token, is registered but has not joined, and media an
    /// earlier connection of the same address left behind is not this one's.
    /// `false` where joins are not tracked.
    fn has_joined(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
        _occupant: OccupancySessionGeneration,
    ) -> bool {
        false
    }

    /// Signaling authority excludes a displaced responder even while the
    /// registry still retains its media to await durable teardown.
    fn direct_call_parties(&self, call_id: &CallId) -> Vec<Identity> {
        self.participants_for_call(call_id)
    }

    /// Whether `identity` is a current party of `call_id` that may join its
    /// media: it holds a join token from this process, or the SFU showed it
    /// in the call. The caller of an unanswered 1:1 call is a party without
    /// either.
    fn may_join_media(&self, call_id: &CallId, identity: &Identity) -> bool {
        self.direct_call_parties(call_id).contains(identity)
            && self.participant_last_minted_at(call_id, identity).is_some()
    }

    /// Wall-clock instant `identity`'s CURRENT registration in
    /// `call_id` was recorded, or `None` when not registered (or when
    /// the implementation does not track registration times). The
    /// durable teardown drain compares this against an intent's
    /// creation time: only a registration that POSTDATES the intent
    /// proves a rejoin — a mere live registration can equally mean
    /// the departure this intent represents was never applied on this
    /// node (#1449 review N1).
    fn participant_registered_at(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        None
    }

    /// Wall-clock instant `identity` most recently received a locally
    /// minted join token for its CURRENT registration in `call_id`, or
    /// `None` when not registered (or when the implementation does not
    /// track mint times). Higher layers can combine this with
    /// [`Self::participant_registered_at`] to distinguish a
    /// freshly-observed participant that this node never minted for
    /// from one that rejoined through a local token issuance.
    fn participant_last_minted_at(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        None
    }

    /// Register `identity` in `call_id` AND bind the registration to
    /// the signaling-session identifier that produced it, atomically
    /// with respect to session-scoped teardown (#1608): a concurrent
    /// [`Self::unregister_call_participant_if_session_matches`] must
    /// never observe the new registration unbound. A repeat join
    /// rebinds to the NEW session's identifier in the same operation.
    /// The binding lives and dies with the registration entry —
    /// webhook-driven removals and reconciliation sweeps clear it
    /// implicitly.
    ///
    /// The default forwards to [`Self::register_call_participant`]
    /// and tracks no binding, which pairs with
    /// [`Self::participant_session_binding`]'s `None` default:
    /// non-tracking implementations accept any session identifier at
    /// teardown, the pre-#1608 behavior.
    fn register_call_participant_with_session(
        &self,
        call_id: &CallId,
        identity: &Identity,
        _session: &SessionBinding,
        _occupant: OccupancySessionGeneration,
    ) {
        self.register_call_participant(call_id, identity);
    }

    /// The signaling-session identifier bound to `identity`'s current
    /// registration in `call_id`, or `None` when unbound (not
    /// registered, restored from a webhook observation, or the
    /// implementation does not track bindings). Teardown handling
    /// treats `None` as "accept any session identifier" — only a
    /// KNOWN current session may refuse a mismatching stale
    /// terminate.
    fn participant_session_binding(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Option<SessionBinding> {
        None
    }

    /// The occupant-session generation bound to `identity`'s current
    /// registration in `call_id`, or `None` when the registration is
    /// unbound (not registered, restored from a webhook/probe, or the
    /// implementation does not track occupancy generations).
    fn participant_occupant_session(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Option<OccupancySessionGeneration> {
        None
    }

    /// Session-scoped teardown (#1608): unregister `identity` from
    /// `call_id` only when the stored session binding accepts the
    /// `presented` identifier — an unbound registration accepts any,
    /// a bound registration requires exact equality (`presented =
    /// None` models a sid that could not become a binding and can
    /// therefore never match a bound session). Check and removal are
    /// atomic in tracking implementations: a terminate that read
    /// binding A must not unregister a registration a concurrent
    /// initiate has just rebound to B. On mismatch NOTHING is mutated
    /// and no SFU-side eviction is scheduled.
    fn unregister_call_participant_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: Option<&SessionBinding>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        match self.participant_session_binding(call_id, identity) {
            Some(bound) if presented != Some(&bound) => SessionScopedTeardown::SessionMismatch,
            _ => SessionScopedTeardown::Applied(self.unregister_call_participant(
                call_id,
                identity,
                observed_sids,
            )),
        }
    }

    /// Occupant-scoped teardown (#1703): unregister `identity` from
    /// `call_id` when the stored occupant generation is exactly
    /// `Some(presented)` and the stored sid binding, if any, accepts `sid`. A registration rebound to a DIFFERENT generation
    /// is always left untouched (no SFU-side eviction). A registration
    /// with NO stored generation (restored from a webhook/probe, or a 1:1
    /// path) is decided by `unbound`: the caller presents
    /// [`UnboundOccupantPolicy::TearDown`] only when it holds independent
    /// evidence that the departure is real (the room actor confirmed the
    /// session left, or the live connection itself asked), and
    /// [`UnboundOccupantPolicy::Keep`] for stale/unconfirmed cleanup so a
    /// restored live replacement is never deleted by an old connection.
    fn unregister_call_participant_if_occupant_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        presented: OccupancySessionGeneration,
        unbound: UnboundOccupantPolicy,
        sid: SidEvidence<'_>,
        observed_sids: Option<&ObservedCallSids>,
    ) -> SessionScopedTeardown {
        match self.participant_occupant_session(call_id, identity) {
            Some(bound) if bound == presented => {}
            None if unbound == UnboundOccupantPolicy::TearDown => {}
            _ => return SessionScopedTeardown::SessionMismatch,
        }
        if !sid.accepts(self.participant_session_binding(call_id, identity).as_ref()) {
            return SessionScopedTeardown::SessionMismatch;
        }
        SessionScopedTeardown::Applied(self.unregister_call_participant(
            call_id,
            identity,
            observed_sids,
        ))
    }

    /// Record that `identity` has left `call_id` and report whether
    /// the call is still active. When the last participant leaves,
    /// the call entry is removed and [`CallState::Ended`] is
    /// returned, allowing the caller to clear the MUC presence
    /// extension. Implementations also revoke every JWT the SFU has
    /// minted for the `(call_id, identity)` pair so a stolen token
    /// can't be replayed after the legitimate hangup, and may
    /// proactively notify the underlying SFU so the call doesn't
    /// linger until the SFU's own session-timeout — production
    /// [`LiveKitSfu`] does this via the LiveKit admin REST API.
    ///
    /// When `identity` was never registered for `call_id`, the
    /// implementation MUST NOT report [`CallState::Ended`] (returning
    /// `Active { remaining }` instead): a stale or replayed teardown
    /// must not trigger room-end broadcast or SFU-side room deletion
    /// for a call the caller does not actually own membership in.
    fn unregister_call_participant(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition;

    /// Same immediate unregister and provider fences, but preserve the
    /// explicit authorization cause through the durable teardown reporter.
    /// A registry-backed service returns `UntrackedParticipant` when the
    /// caller must recheck current authorization before a provider removal.
    fn unregister_call_participant_for_removal(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        _cause: ParticipantRemovalCause,
    ) -> TeardownDisposition {
        self.unregister_call_participant(call_id, identity, observed_sids)
    }

    /// Targeted revocation of ONE issued JWT for the pair (#1444):
    /// moves `jti` into the revocation set without touching the
    /// participant's registration or their other issuances, then
    /// schedules the same generation/SID-guarded `RemoveParticipant`
    /// convergence path that a full unregister uses when the
    /// revocation empties the pair's active issuance window (the
    /// downgrade-to-nothing case). LiveKit never consults our revoked
    /// map on join, so active enforcement for a live holder has to
    /// happen through the admin API rather than by local bookkeeping
    /// alone.
    ///
    /// If the revoked token is first used only AFTER this local
    /// revocation, convergence still comes from that guarded eject
    /// once the live participant becomes observable again (for
    /// example through a later participant-join observation or room
    /// adoption/reconciliation).
    ///
    /// Implementations MUST ignore a `jti` that is not currently
    /// tracked in the pair's issued window: the identifier arrives
    /// from an unverified claim in the bounced stanza, and recording
    /// revocations for JTIs the server never minted would let crafted
    /// undeliverable IQs grow the revocation set without bound.
    fn revoke_issued_token(&self, call_id: &CallId, identity: &Identity, jti: &Jti);

    /// Stage the credential hash from a verified departure for the exact call binding.
    fn stage_departed_credential_revocation(
        &self,
        _call_id: &CallId,
        _binding_id: CallBindingId,
        _identity: &Identity,
        _jti_hash: &JtiHash,
        _observed_at: DateTime<Utc>,
    ) {
    }

    /// Wait for revocations already staged for this participant to commit within a short deadline.
    fn wait_for_revocation_persistence(
        &self,
        _call_id: &CallId,
        _identity: &Identity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        Box::pin(std::future::ready(true))
    }

    /// Session-scoped variant of [`Self::note_participant_left`]
    /// (#1608): apply the local-only cleanup only when the stored
    /// session binding accepts `presented` (unbound accepts any, bound
    /// requires equality). Check and removal are atomic in tracking
    /// implementations, so a signaling-driven cleanup that raced a
    /// same-identity rebind cannot remove the NEW session's
    /// registration.
    fn note_participant_left_if_session_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: Option<&SessionBinding>,
    ) -> SessionScopedTeardown {
        match self.participant_session_binding(call_id, identity) {
            Some(bound) if presented != Some(&bound) => SessionScopedTeardown::SessionMismatch,
            _ => SessionScopedTeardown::Applied(self.note_participant_left(
                call_id,
                identity,
                observed_sids,
            )),
        }
    }

    /// Occupant-scoped variant of [`Self::note_participant_left`] (#1703):
    /// apply the local-only cleanup only when the stored occupant generation
    /// is exactly `Some(presented)` (or unbound with
    /// [`UnboundOccupantPolicy::TearDown`]) AND the stored sid binding, if
    /// any, equals `session` (the #1608 rule). Check and removal are atomic
    /// in tracking implementations, so a connection-originated Muji clear
    /// that raced a re-registration — by a NEWER connection generation, or
    /// by the SAME connection under a new sid — cannot remove it.
    fn note_participant_left_if_occupant_matches(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        presented: OccupancySessionGeneration,
        unbound: UnboundOccupantPolicy,
        sid: SidEvidence<'_>,
    ) -> SessionScopedTeardown {
        match self.participant_occupant_session(call_id, identity) {
            Some(bound) if bound == presented => {}
            None if unbound == UnboundOccupantPolicy::TearDown => {}
            _ => return SessionScopedTeardown::SessionMismatch,
        }
        // The #1608 sid rule still applies: the same connection (same
        // generation) may have re-initiated under a new sid while this
        // terminate was in flight.
        if !sid.accepts(self.participant_session_binding(call_id, identity).as_ref()) {
            return SessionScopedTeardown::SessionMismatch;
        }
        SessionScopedTeardown::Applied(self.note_participant_left(call_id, identity, observed_sids))
    }

    /// Local-only cleanup driven by an SFU-originated signal that
    /// `identity` has already left `call_id` (e.g. LiveKit's
    /// `participant_left` webhook). Mirrors the bookkeeping side of
    /// [`Self::unregister_call_participant`] — registry removal +
    /// JWT revocation — but MUST NOT issue a corresponding admin
    /// call back to the SFU: the webhook is the acknowledgement
    /// that the SFU already evicted the participant, and a
    /// back-channel `RemoveParticipant` would amplify into a wasted
    /// round-trip plus a race window against quick rejoins.
    fn note_participant_left(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
    ) -> TeardownDisposition;

    /// Learn observed room/participant sids for an existing
    /// `(call_id, identity)` without changing membership or issuing
    /// admin calls. Used by SID-bearing informational events such as
    /// `participant_joined` so later teardown can reject an older call
    /// incarnation reusing the same human room name.
    ///
    /// Implementations MUST NOT create new call or participant entries
    /// from this method. If either is unknown, the observation is
    /// ignored and reported as applied. A join-side room-SID mismatch
    /// is pending until reconciliation rotates the stored incarnation;
    /// a leave-side mismatch is stale and remains a no-op.
    fn observe_call_participant_sids(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed_sids: Option<&ObservedCallSids>,
        direction: SidObservationDirection,
    ) -> SidObservationDisposition;

    /// Push replacement media grants to a live participant after an
    /// XEP-0045 voice change, without disconnecting them: losing voice
    /// becomes listen-only immediately (the SFU force-unpublishes
    /// their tracks), regaining it lets them publish without
    /// renegotiating. The remote leg is fire-and-forget like
    /// [`Self::unregister_call_participant`]'s.
    ///
    /// This runs unconditionally, exactly like
    /// `unregister_call_participant`'s `RemoveParticipant`: the SFU may
    /// know about a participant our per-process registry has lost
    /// track of (a reconnect after `participant_left`, a room actor
    /// that migrated between cluster nodes, reconciliation sweeps).
    /// Gating on local registration would make the *downgrade* fail
    /// open, which is the one direction that must never be skipped.
    ///
    /// A downgrade also revokes every outstanding JWT minted for the
    /// `(call_id, identity)` pair. NOTE: that revocation is local
    /// bookkeeping only — LiveKit derives permissions from the JWT at
    /// join time and never consults [`Self::is_revoked`], so a token
    /// minted before the downgrade still admits its holder with the
    /// old grants until `exp`. The mechanism that actually closes
    /// that window is re-asserting permissions when LiveKit reports
    /// the participant joined (`participant_joined` webhook); the
    /// revocation entry exists for the future
    /// LiveKit-cooperative-validation path and for local replay
    /// checks.
    fn update_participant_capabilities(
        &self,
        call_id: &CallId,
        identity: &Identity,
        capabilities: MediaCapabilities,
    );

    /// Returns `true` if the SFU has marked `jti` as revoked. Useful
    /// for tests + future LiveKit-cooperative validation: when
    /// LiveKit gains the ability to delegate token verification back
    /// to the issuer (e.g. via a webhook), this is the source of
    /// truth.
    fn is_revoked(&self, jti: &Jti) -> bool;

    /// Resolve an untrusted issuer to a unique credential, without consulting
    /// any room, tenant binding or unverified body. Unknown issuers fail closed.
    fn webhook_signer(&self, _issuer: &crate::ApiKey) -> Option<crate::WebhookSigner> {
        None
    }

    /// After authentication, require the active call route to match the signer.
    fn accepts_webhook(
        &self,
        _call_id: &CallId,
        issuer: &crate::ApiKey,
        signer: &crate::WebhookSigner,
    ) -> bool {
        self.webhook_signer(issuer)
            .is_some_and(|current| current.same_provider(signer))
    }

    /// Inspect the configured secret for an existing route. Never select a
    /// webhook verifier from an unverified room name.
    fn webhook_secret_for_room(&self, owner: Option<&crate::CallRoomOwner>) -> Option<ApiSecret>;

    /// The signing secret of the provider bound to this call, if routed.
    fn webhook_secret_for_call(&self, call_id: &CallId) -> Option<ApiSecret> {
        self.webhook_secret_for_room(crate::CallRoomOwner::parse(call_id.as_str()).as_ref())
    }

    /// Whether `account`'s tenant offers calls: calls are enabled for it and
    /// an SFU it may use is configured. A single SFU serves everyone.
    fn serves_calls(&self, _account: &BareJid) -> bool {
        true
    }

    /// Whether the current SFU of this account's tenant has a verified companion.
    /// Commands must use this query at discovery and execution; it never gates calls.
    fn companion_ready(&self, _account: &BareJid, _companion: crate::Companion) -> bool {
        false
    }

    /// Where `identity`'s client reaches this SFU's TURN service, when the
    /// implementation knows. `None` leaves the caller's own host and ports.
    fn turn_endpoint(&self, _identity: &Identity) -> Option<TurnEndpoint> {
        None
    }

    /// TURN discovery must distinguish an implementation that leaves relay
    /// coordinates to the caller from a router whose selected SFU is
    /// unavailable. The latter must not fall back to another provider.
    fn discover_turn_endpoint(
        &self,
        identity: &Identity,
    ) -> Result<Option<TurnEndpoint>, SfuError> {
        Ok(self.turn_endpoint(identity))
    }

    /// Snapshot the currently-registered identities for `call_id`.
    /// Used by the LiveKit webhook handler's `room_finished` arm to
    /// clean up any per-participant state that an earlier
    /// `participant_left` retry-exhausted before the room closed.
    /// Returns an empty vec when the call has no recorded participants
    /// (either never registered or already drained).
    fn participants_for_call(&self, call_id: &CallId) -> Vec<Identity>;

    /// How many of [`Self::participants_for_call`] may publish media and how
    /// many only receive it, as this process last knew: from the token it
    /// minted, a grant the SFU accepted from it, or the SFU's own roster at
    /// reconciliation.
    /// A participant about whom it knows none of these counts as a
    /// publisher, the kind that costs the SFU more.
    fn media_access_counts(&self, call_id: &CallId) -> MediaAccessCounts;
}

/// Preparation is the asynchronous adapter seam; authorization and publication
/// remain separate, and the existing synchronous publication uses its CAS fence.
pub type ParticipantPreparationFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<ParticipantRegistrationExpectation, ParticipantPreparationError>>
            + Send
            + 'a,
    >,
>;

/// Future returned by [`SfuReconciler::reconcile_active_calls`]. Named
/// so the boxed-future shape stays readable at the trait + impl sites.
pub type ReconcileFuture<'a> = Pin<Box<dyn Future<Output = ReconcilePassSummary> + Send + 'a>>;

/// Typed, telemetry-free result of one LiveKit reconciliation pass.
/// `waddle-server` translates these values into process metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcilePassSummary {
    pub swept: Vec<(CallId, Identity)>,
    pub rooms_examined: u64,
    pub rooms_adopted: u64,
    pub rooms_swept: u64,
    pub occupancy_failures: u64,
    /// Entries discarded from a dedicated provider's initial room inventory.
    pub foreign_rooms_dropped: u64,
}

/// Periodic reconciliation against the SFU's ground truth.
///
/// Separate periodic provider I/O from [`SfuService`]'s call setup and
/// accounting operations. A background task in
/// `waddle-server` drives this on an interval so that a lost
/// `participant_left` / `room_finished` webhook delivery cannot leave
/// a permanent ghost in the registry (and therefore in MUC presence):
/// LiveKit, not our in-memory registry, is the authority on who is
/// actually connected.
pub trait SfuReconciler: Send + Sync + 'static {
    /// Discover active LiveKit rooms, adopt missing registry entries,
    /// and sweep entries LiveKit no longer reports as connected while
    /// respecting the registration grace window. The summary includes
    /// swept identities for idempotent MUC Muji presence cleanup.
    fn reconcile_active_calls(&self, grace: chrono::Duration) -> ReconcileFuture<'_>;

    /// Reconcile only calls belonging to this provider. An adapter without
    /// scoped reconciliation must not adopt or sweep unselected calls.
    fn reconcile_active_calls_matching<'a>(
        &'a self,
        _grace: chrono::Duration,
        _includes: std::sync::Arc<dyn Fn(&CallId) -> bool + Send + Sync>,
    ) -> ReconcileFuture<'a> {
        Box::pin(async { ReconcilePassSummary::default() })
    }

    /// The identities the SFU itself reports as currently connected to
    /// `call_id`. `Some(vec![])` means the SFU confirmed nobody is
    /// connected; `None` means the SFU could not be reached, so absence
    /// is UNCONFIRMED.
    ///
    /// Authoritative and cluster-wide, unlike
    /// [`SfuService::participants_for_call`], which only sees the
    /// calling process's registry. Any convergence decision that must
    /// hold across nodes — notably the voice-grant reconciliation
    /// backstop, which runs on whichever node claims a room and not
    /// necessarily the node that registered the participant — MUST use
    /// this rather than the local registry, or it silently skips
    /// participants and fails open.
    ///
    /// Callers MUST NOT treat `None` as "nobody is connected": doing so
    /// lets a LiveKit outage silently disable the convergence that
    /// depends on this, which is a security-relevant backstop.
    fn live_participants<'a>(&'a self, call_id: &'a CallId) -> LiveParticipantsFuture<'a>;
}

/// Future returned by [`SfuReconciler::live_participants`].
pub type LiveParticipantsFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Vec<Identity>>> + Send + 'a>>;
