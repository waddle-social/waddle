//! Implementation behind the parent module facade.

use super::Element;
use super::HashMap;
use super::Iq;
use super::IqHandler;
use super::PendingCallSetupRoute;
use super::Stanza;
use super::NS_JINGLE;
use super::{find_muji, Muji};
use super::{Action, Content, Disposition, Jingle, SessionId, Transport};
use super::{Arc, Mutex, MutexGuard};
use super::{BareJid, Jid};
use super::{
    CallControlRateLimitedSurface, CallSetupFailureReason, MetricAttribute, SfuDenialReason,
    TenantLabel,
};
use super::{
    CallCorrelationId, CallId, Identity, MediaCapabilities, SessionBinding, SessionScopedTeardown,
    SfuError, SfuService,
};
use super::{DefinedCondition, ErrorType, StanzaError};
use super::{Duration, Instant};
use super::{
    IssuedTransport, TransportParseError, WaddleLiveKitTransport, NS_WADDLE_LIVEKIT_TRANSPORT,
};
use super::{MujiActionRateLimit, SessionInitiateRateLimit, TerminateRateLimit};
use super::{OutboundEvent, StanzaContext};
use crate::protocol::traits::BindingDispatchOutcome;
use waddle_sfu::{
    CallBindingId, CallsDenial, MintGrant, SessionPublication, TeardownDisposition,
    TeardownReceipt, TeardownResolution, TenantCallsPolicy,
};
use waddle_xmpp_core::OccupancySessionGeneration;

/// XEP-0298 conference-info namespace. We use only the `isfocus`
/// attribute on a single element to signal that the Jingle peer
/// (the SFU mixer) is a conference focus rather than a P2P peer —
/// matching av-conferences ProtoXEP usage and the XEP-0298
/// "Creating a conference call" shape. The full COIN spec (participant
/// rosters, media descriptions per participant, etc.) is NOT
/// implemented; only this single discriminator is on the wire.
pub const NS_COIN: &str = "urn:xmpp:coin:1";
pub(in crate::protocol::handlers::jingle) const PENDING_DM_INVITE_TTL: Duration =
    Duration::from_secs(10 * 60);

/// Mixer-JID prefix. A Muji-bearing Jingle session-initiate MUST
/// be addressed to `calls.<server-domain>` so the server can
/// distinguish it from a peer-to-peer Jingle on its own dispatcher.
/// Single seam to swap for an externalised XEP-0114 component
/// later if scaling demands.
pub const MIXER_LOCALPART: &str = "calls";

/// One in-flight Jingle call-setup attempt, for the
/// `waddle.call.setup.*` success-rate family (#1452).
///
/// Live only for `session-initiate`: `session-accept`,
/// `transport-info` and friends share the same code paths but are not
/// setups, and counting them would poison the denominator. When live,
/// construction has already counted `attempted`, and the caller must
/// finish it with exactly one [`CallSetupAttempt::ok`] or
/// [`CallSetupAttempt::failed`] on every return path.
#[derive(Clone, Copy)]
pub(in crate::protocol::handlers::jingle) struct CallSetupAttempt {
    pub(in crate::protocol::handlers::jingle) live: bool,
    tenant: TenantLabel,
}

impl CallSetupAttempt {
    /// Open an attempt, counting `attempted` when this really is a
    /// `session-initiate`.
    pub(in crate::protocol::handlers::jingle) fn open(
        is_session_initiate: bool,
        tenant: TenantLabel,
    ) -> Self {
        if is_session_initiate {
            crate::telemetry::call::increment_call_setup_attempted(tenant);
        }
        Self {
            live: is_session_initiate,
            tenant,
        }
    }

    pub(in crate::protocol::handlers::jingle) fn ok(self) {
        if self.live {
            crate::telemetry::call::increment_call_setup_ok(self.tenant);
        }
    }

    /// Hand a live attempt off to the routing layer instead of closing
    /// it here (#1488): the route disposition — delivered vs. no usable
    /// resource — is only known after the sans-I/O boundary, so the
    /// interpreter closes the attempt via the returned ticket.
    pub(in crate::protocol::handlers::jingle) fn handed_to_router(
        self,
    ) -> Option<PendingCallSetupRoute> {
        self.live.then(|| PendingCallSetupRoute::open(self.tenant))
    }

    pub(in crate::protocol::handlers::jingle) fn failed(self, reason: CallSetupFailureReason) {
        if self.live {
            crate::telemetry::call::increment_call_setup_failed(reason, self.tenant);
        }
    }
}

/// Build the mixer JID for a given server domain, e.g.
/// `calls.waddle.social` for domain `waddle.social`.
pub fn calls_mixer_jid(server_domain: &str) -> BareJid {
    let raw = format!("{MIXER_LOCALPART}.{server_domain}");
    raw.parse()
        .unwrap_or_else(|_| panic!("server domain produced an invalid mixer JID: {raw}"))
}

/// Predicate for the Jingle federation guard: returns `true` iff
/// `peer` is reachable without crossing a server boundary.
///
/// Two shapes count as local:
/// - the apex domain (regular P2P Jingle to another local account), or
/// - the local SFU mixer component JID (`calls.<ctx.domain>`, the
///   XEP-0272 Muji path).
pub(in crate::protocol::handlers::jingle) fn is_local_jingle_peer(
    peer: &Jid,
    ctx: &StanzaContext<'_>,
) -> bool {
    if peer.domain() == ctx.full_jid.domain() {
        return true;
    }
    peer.to_bare() == calls_mixer_jid(ctx.domain)
}

/// Predicate for the Muji payload gate: returns `true` iff `room` is
/// a MUC room on this tenant's configured MUC service.
///
/// XEP-0272 §Joining lets the room JID range over any conference,
/// but accepting foreign rooms here would mint local LiveKit tokens
/// scoped to attacker-supplied call ids and pollute the participant
/// registry. Other servers should run their own SFU; this gate stops
/// us proxying as theirs.
pub(in crate::protocol::handlers::jingle) fn is_local_muji_room(
    room: &BareJid,
    ctx: &StanzaContext<'_>,
) -> bool {
    room_is_on_local_muc_service(room, ctx.muc_domain)
}

/// Apply the same configured service check to the payload guard and to
/// the WebSocket layer's binding lookup for follow-up actions.
pub fn room_is_on_local_muc_service(room: &BareJid, muc_domain: Option<&str>) -> bool {
    muc_domain == Some(room.domain().as_str())
}

#[derive(Clone)]
pub struct JingleHandler {
    pub(in crate::protocol::handlers::jingle) sfu: Arc<dyn SfuService>,
    pub(in crate::protocol::handlers::jingle) pending_dm_invites:
        Arc<Mutex<HashMap<CallId, PendingDmInvite>>>,
    // Per-bare-JID rate limit on `session-initiate` only. Shared via
    // Arc so cloning the handler (the dispatcher clones it on
    // registration) keeps every clone hitting the same bucket map.
    pub(in crate::protocol::handlers::jingle) session_initiate_rate_limit:
        Arc<SessionInitiateRateLimit>,
    pub(in crate::protocol::handlers::jingle) terminate_rate_limit: Arc<TerminateRateLimit>,
    pub(in crate::protocol::handlers::jingle) muji_action_rate_limit: Arc<MujiActionRateLimit>,
    /// Muji sessions this mixer has accepted, keyed by the initiator's
    /// full JID and the Jingle `sid`. XEP-0166 identifies every
    /// follow-up action by `sid` alone, and XEP-0272 puts `<muji/>`
    /// only on the session-initiate, so a standards-following peer's
    /// plain `session-terminate` / `session-info` to the mixer is
    /// resolved to its room through this map.
    pub(in crate::protocol::handlers::jingle) mixer_sessions:
        Arc<Mutex<HashMap<MixerSessionKey, BareJid>>>,
}

/// Identity of one accepted mixer session: the initiator's full JID
/// and the Jingle `sid` it chose.
pub(in crate::protocol::handlers::jingle) type MixerSessionKey = (jid::FullJid, String);

/// Prune dead mixer-session entries once the map grows past this many
/// rows. Entries are only recorded after a session-initiate has
/// registered the participant with the SFU and passed the
/// session-initiate rate limit, so the map is already bounded by the
/// registry; pruning drops rows whose registration was swept by the
/// webhook or reconciler.
const MIXER_SESSION_PRUNE_THRESHOLD: usize = 4096;

#[derive(Clone, Debug)]
pub(in crate::protocol::handlers::jingle) struct PendingDmInvite {
    pub(in crate::protocol::handlers::jingle) initiator: Identity,
    pub(in crate::protocol::handlers::jingle) responder: Identity,
    pub(in crate::protocol::handlers::jingle) created_at: Instant,
    binding_id: Option<CallBindingId>,
    /// Leave a claim in the map until publication, so a racing terminate
    /// can invalidate it and dropping the waiter cannot restore authority.
    claim: Option<uuid::Uuid>,
}

impl PendingDmInvite {
    pub(in crate::protocol::handlers::jingle) fn new(
        initiator: Identity,
        responder: Identity,
    ) -> Self {
        Self {
            initiator,
            responder,
            created_at: Instant::now(),
            binding_id: None,
            claim: None,
        }
    }

    fn current_claim(&self, handler: &JingleHandler, call: &CallId) -> bool {
        handler
            .lock_pending_dm_invites()
            .get(call)
            .is_some_and(|current| current.claim.is_some() && current.claim == self.claim)
    }

    fn settle_claim(&self, handler: &JingleHandler, call: &CallId, consumed: bool) {
        let mut pending = handler.lock_pending_dm_invites();
        if let Some(current) = pending.get_mut(call) {
            if current.claim.is_some() && current.claim == self.claim {
                if consumed || current.is_expired(Instant::now()) {
                    pending.remove(call);
                } else {
                    current.claim = None;
                }
            }
        }
    }

    pub(in crate::protocol::handlers::jingle) fn matches_parties(
        &self,
        initiator: &Identity,
        responder: &Identity,
    ) -> bool {
        &self.initiator == initiator && &self.responder == responder
    }

    pub(in crate::protocol::handlers::jingle) fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.created_at) >= PENDING_DM_INVITE_TTL
    }
}

/// Validated credential-bearing Jingle work. The interpreter must first
/// establish the owning tenant's durable SFU binding, then resume exactly
/// once against that bound provider (never the current-manifest fallback).
pub struct PreparedJingle {
    handler: JingleHandler,
    iq: Iq,
    call_id: CallId,
    attempt: Option<CallSetupAttempt>,
    kind: Option<PreparedJingleKind>,
    /// What [`PreparedJingle::admit`] granted; [`PreparedJingle::resume`]
    /// mints for nothing else.
    grant: Option<MintGrant>,
}

/// Credential-bearing events held until the owning database commits and
/// any post-mint Muji retirement persistence/occupancy checks complete.
pub struct PreparedJinglePublication {
    pub events: Vec<OutboundEvent>,
    pub muji_completion: Option<MujiPublicationCompletion>,
    pub direct_completion: Option<DirectPublicationCompletion>,
}

impl PreparedJinglePublication {
    /// Whether the events carry a join token. A negotiation that issued none
    /// only answers the requester, and has nothing to complete.
    pub fn issued_token(&self) -> bool {
        self.muji_completion.is_some() || self.direct_completion.is_some()
    }
}

impl From<Vec<OutboundEvent>> for PreparedJinglePublication {
    fn from(events: Vec<OutboundEvent>) -> Self {
        Self {
            events,
            muji_completion: None,
            direct_completion: None,
        }
    }
}

enum DirectInviteAction {
    Install(PendingDmInvite),
    Claimed(PendingDmInvite),
}

/// A responder may only observe a newly published direct invite after its
/// owning binding transaction committed. Restore a claimed acceptance when
/// that transaction fails, without superseding any newer invitation.
pub struct DirectPublicationCompletion {
    handler: JingleHandler,
    call_id: CallId,
    action: Option<DirectInviteAction>,
}

impl DirectPublicationCompletion {
    pub fn complete(mut self) {
        match self.action.take() {
            None => {}
            Some(DirectInviteAction::Claimed(invite)) => {
                invite.settle_claim(&self.handler, &self.call_id, true)
            }
            Some(DirectInviteAction::Install(invite)) => {
                let mut pending = self.handler.lock_pending_dm_invites();
                prune_expired_pending_dm_invites(&mut pending);
                if pending
                    .get(&self.call_id)
                    .is_none_or(|newer| newer.created_at <= invite.created_at)
                {
                    pending.insert(self.call_id.clone(), invite);
                }
            }
        }
    }
}

impl Drop for DirectPublicationCompletion {
    fn drop(&mut self) {
        if let Some(DirectInviteAction::Claimed(invite)) = self.action.take() {
            invite.settle_claim(&self.handler, &self.call_id, false);
        }
    }
}

/// Keep a Muji setup attempt live across commit and the final retirement
/// write. Dropping an unpublished reply closes it as one failure.
pub struct MujiPublicationCompletion(Option<CallSetupAttempt>);

impl MujiPublicationCompletion {
    pub fn complete(mut self) {
        if let Some(attempt) = self.0.take() {
            attempt.ok();
        }
    }
}

impl Drop for MujiPublicationCompletion {
    fn drop(&mut self) {
        if let Some(attempt) = self.0.take() {
            attempt.failed(CallSetupFailureReason::MediaPreparationFailed);
        }
    }
}

struct DirectNegotiation {
    jingle: Jingle,
    peer: Jid,
    peer_identity: Identity,
    self_identity: Identity,
    claimed_invite: Option<PendingDmInvite>,
    binding_id: Option<CallBindingId>,
}

struct MujiNegotiation {
    jingle: Jingle,
    room_jid: BareJid,
    session: SessionBinding,
    identity: Identity,
    occupant_session: OccupancySessionGeneration,
}

enum PreparedJingleKind {
    Direct(DirectNegotiation),
    Muji(MujiNegotiation),
}

impl PreparedJingle {
    pub fn call_id(&self) -> &CallId {
        &self.call_id
    }

    pub fn allow_new(&self) -> bool {
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Direct(direct)) => {
                direct.jingle.action == Action::SessionInitiate
            }
            Some(PreparedJingleKind::Muji(_)) => true,
            None => false,
        }
    }

    pub fn muji_room(&self) -> Option<&BareJid> {
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Muji(room)) => Some(&room.room_jid),
            _ => None,
        }
    }

    /// The accepted direct invite names an exact call incarnation; a delayed
    /// accept cannot authorize a successor that reused the same SID.
    pub fn expected_accept_binding(&self) -> Option<CallBindingId> {
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Direct(direct)) => direct.claimed_invite.as_ref()?.binding_id,
            _ => None,
        }
    }

    /// Every participant whose registration or join token this prepared
    /// publication will touch. Direct signaling registers the authenticated
    /// sender and mints for its peer; neither identity can safely pass a
    /// pending provider removal targeting it.
    pub fn admission_identities(&self) -> Vec<Identity> {
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Direct(direct)) => {
                vec![direct.self_identity.clone(), direct.peer_identity.clone()]
            }
            Some(PreparedJingleKind::Muji(room)) => vec![room.identity.clone()],
            None => Vec::new(),
        }
    }

    fn mint_identity(&self) -> Option<&Identity> {
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Direct(direct)) => Some(&direct.peer_identity),
            Some(PreparedJingleKind::Muji(room)) => Some(&room.identity),
            None => None,
        }
    }

    /// Run ownership and participant checks before provider preparation and
    /// keep the grant for [`Self::resume`]. The room limit is the binding
    /// store's, which answers when it starts the call. A disabled tenant may continue only an
    /// existing binding; the durable authority still enforces that binding's
    /// drain deadline. The grant's token lifetime is the policy's at this
    /// check.
    pub fn admit(&mut self, ctx: &StanzaContext<'_>, existing: bool) -> Result<(), CallsDenial> {
        self.grant = None;
        let Some(identity) = self.mint_identity() else {
            return Ok(());
        };
        let mut policy = ctx.calls.without_room_limit();
        policy.enabled |= existing;
        self.grant = Some(policy.authorize(
            &*self.handler.sfu,
            ctx.domain,
            ctx.muc_domain,
            &self.call_id,
            identity,
        )?);
        Ok(())
    }

    pub fn reject_policy(mut self, denial: CallsDenial) -> Vec<OutboundEvent> {
        if let Some(identity) = self.mint_identity() {
            record_sfu_token_denial(&self.call_id, identity, denial);
        }
        if let Some(attempt) = self.attempt.take() {
            attempt.failed(calls_denial_failure_reason(denial));
        }
        match self.kind.as_ref() {
            Some(PreparedJingleKind::Direct(direct)) => RewriteError::CallsDenied(denial)
                .into_error_reply(&self.iq, &direct.jingle.sid, &direct.peer),
            _ => calls_denial_reply(&self.iq, denial),
        }
    }

    /// Close the single setup attempt when an interpreter-side admission
    /// or occupancy check fails. Dropping restores any claimed DM invite.
    pub fn fail(mut self, reason: CallSetupFailureReason) {
        if let Some(attempt) = self.attempt.take() {
            attempt.failed(reason);
        }
    }

    /// Resume under the router's exact-binding guard. The selected
    /// concrete provider is used for every synchronous mint/registration
    /// in this continuation, not reselected from the manifest.
    pub fn resume(
        mut self,
        ctx: &StanzaContext<'_>,
        binding_id: CallBindingId,
        sfu: Arc<dyn SfuService>,
    ) -> PreparedJinglePublication {
        let (Some(kind), Some(attempt)) = (self.kind.take(), self.attempt.take()) else {
            return Vec::new().into();
        };
        let mut handler = self.handler.clone();
        handler.sfu = sfu;
        // Admission and policy checks have already run against the owning
        // tenant/router; re-counting rooms on one provider would ignore
        // calls on the tenant's other (draining) provider. Mint only for
        // what that admission granted.
        let Some(grant) = self.grant.take() else {
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                &self.iq,
                DefinedCondition::Forbidden,
                "call was not admitted by its tenant",
            )
            .into();
        };
        let admission = Admission::Granted(grant);
        match kind {
            PreparedJingleKind::Direct(mut direct) => {
                direct.binding_id = Some(binding_id);
                handler.finish_session_negotiation(
                    &self.iq,
                    ctx,
                    &self.call_id,
                    attempt,
                    direct,
                    admission,
                )
            }
            PreparedJingleKind::Muji(room) => handler.finish_muji_session_initiate(
                &self.iq,
                ctx,
                &self.call_id,
                attempt,
                room,
                admission,
            ),
        }
    }
}

impl Drop for PreparedJingle {
    fn drop(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            attempt.failed(CallSetupFailureReason::MediaPreparationFailed);
        }
        if let Some(PreparedJingleKind::Direct(direct)) = self.kind.as_mut() {
            if let Some(invite) = direct.claimed_invite.take() {
                invite.settle_claim(&self.handler, &self.call_id, false);
            }
        }
    }
}

impl std::fmt::Debug for JingleHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JingleHandler").finish_non_exhaustive()
    }
}

impl JingleHandler {
    pub fn new(sfu: Arc<dyn SfuService>) -> Self {
        Self {
            sfu,
            pending_dm_invites: Arc::new(Mutex::new(HashMap::new())),
            session_initiate_rate_limit: Arc::new(SessionInitiateRateLimit::with_defaults()),
            terminate_rate_limit: Arc::new(TerminateRateLimit::with_defaults()),
            muji_action_rate_limit: Arc::new(MujiActionRateLimit::with_defaults()),
            mixer_sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Test-only constructor allowing a custom rate-limit policy.
    #[cfg(test)]
    pub fn with_rate_limit(
        sfu: Arc<dyn SfuService>,
        rate_limit: Arc<SessionInitiateRateLimit>,
    ) -> Self {
        Self {
            sfu,
            pending_dm_invites: Arc::new(Mutex::new(HashMap::new())),
            session_initiate_rate_limit: rate_limit,
            terminate_rate_limit: Arc::new(TerminateRateLimit::with_defaults()),
            muji_action_rate_limit: Arc::new(MujiActionRateLimit::with_defaults()),
            mixer_sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub fn with_rate_limits(
        sfu: Arc<dyn SfuService>,
        session_initiate_rate_limit: Arc<SessionInitiateRateLimit>,
        terminate_rate_limit: Arc<TerminateRateLimit>,
        muji_action_rate_limit: Arc<MujiActionRateLimit>,
    ) -> Self {
        Self {
            sfu,
            pending_dm_invites: Arc::new(Mutex::new(HashMap::new())),
            session_initiate_rate_limit,
            terminate_rate_limit,
            muji_action_rate_limit,
            mixer_sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

/// A successful hangup response or forwarded terminate cannot leave the
/// transport until every departing participant has durable retry custody.
#[derive(Default)]
pub struct PendingHangup {
    receipts: Vec<TeardownReceipt>,
    finish: Option<Box<dyn FnOnce() + Send>>,
}

impl PendingHangup {
    fn capture(&mut self, result: TeardownDisposition) {
        if let TeardownDisposition::Pending(receipt) = result {
            self.receipts.push(receipt);
        }
    }

    /// Whether a writer owns work that can outlive the requesting socket.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        !self.receipts.is_empty()
    }

    pub async fn complete(self) -> Result<(), TeardownResolution> {
        for receipt in self.receipts {
            match receipt.wait().await {
                TeardownResolution::Applied(_) => {}
                other => return Err(other),
            }
        }
        if let Some(finish) = self.finish {
            finish();
        }
        Ok(())
    }
}

#[derive(Default)]
struct PendingJingle<'a> {
    admission: Option<&'a mut Option<PreparedJingle>>,
    hangup: Option<&'a mut PendingHangup>,
}

impl IqHandler for JingleHandler {
    fn namespace(&self) -> &'static str {
        NS_JINGLE
    }

    fn handle(&self, iq: &Iq, ctx: &StanzaContext<'_>) -> Vec<OutboundEvent> {
        self.handle_inner(iq, ctx, PendingJingle::default(), None)
    }

    fn handle_for_binding(&self, iq: &Iq, ctx: &StanzaContext<'_>) -> BindingDispatchOutcome {
        let mut pending = None;
        let events = self.handle_inner(
            iq,
            ctx,
            PendingJingle {
                admission: Some(&mut pending),
                hangup: None,
            },
            None,
        );
        match pending {
            Some(prepared) => BindingDispatchOutcome::Admit(Box::new(prepared)),
            None => BindingDispatchOutcome::Complete(events),
        }
    }

    fn handle_with_hangup(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
        route: Option<(&CallId, Arc<dyn SfuService>)>,
        hangup: &mut PendingHangup,
    ) -> Vec<OutboundEvent> {
        let mut handler = self.clone();
        let bound = route.map(|(id, provider)| {
            handler.sfu = provider;
            id
        });
        handler.handle_inner(
            iq,
            ctx,
            PendingJingle {
                admission: None,
                hangup: Some(hangup),
            },
            bound,
        )
    }
}

impl JingleHandler {
    fn handle_inner(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
        pending: PendingJingle<'_>,
        bound_followup: Option<&CallId>,
    ) -> Vec<OutboundEvent> {
        let Some(jingle_elem) = iq_set_jingle(iq) else {
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "expected IQ set with a <jingle/> payload",
            );
        };

        let jingle = match Jingle::try_from(jingle_elem.clone()) {
            Ok(j) => j,
            Err(_) => {
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "malformed <jingle/> stanza",
                );
            }
        };

        // #1452: from here on the action is known, so a rejection can
        // be attributed to the call-setup success rate. Pre-dispatch
        // rejections count the attempted/failed pair together because
        // the per-attempt tracker downstream never gets to open.
        let is_setup = matches!(jingle.action, Action::SessionInitiate);
        if bound_followup.is_some()
            && matches!(
                jingle.action,
                Action::SessionInitiate | Action::SessionAccept
            )
        {
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "credential-bearing Jingle requires durable admission",
            );
        }

        let Some(peer) = iq.to().cloned() else {
            if is_setup {
                crate::telemetry::call::record_call_setup_rejected(
                    CallSetupFailureReason::BadRequest,
                    ctx.tenant,
                );
            }
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Jingle stanza missing 'to' attribute",
            );
        };

        // Same-domain guard. Federation isn't supported until the
        // cross-server token / SFU trust story is designed (see PR
        // description). Reject cross-domain Jingle stanzas at the
        // boundary with a clear `feature-not-implemented` so the
        // initiator sees an actionable error instead of a token
        // their peer's server can't make use of.
        //
        // "Local" means either the apex domain (P2P) or the local
        // SFU mixer's component JID (`calls.<ctx.domain>`, Muji path).
        // The mixer JID is a synthetic XMPP component identifier and
        // intentionally lives on its own subdomain to disambiguate it
        // from P2P Jingle on the dispatcher — it does NOT correspond
        // to a deployed host, so a strict `peer.domain() == ctx.full_jid.domain()`
        // would misclassify the local mixer as a remote server.
        if !is_local_jingle_peer(&peer, ctx) {
            if is_setup {
                crate::telemetry::call::record_call_setup_rejected(
                    CallSetupFailureReason::FederationUnsupported,
                    ctx.tenant,
                );
            }
            return error_reply(
                iq,
                DefinedCondition::FeatureNotImplemented,
                "Jingle calling is currently single-domain only; federation is not yet supported",
            );
        }

        // XEP-0272 §Joining: a Jingle session-initiate may embed a
        // `<muji room='…'/>` element to signal "this Jingle is for
        // joining the SFU-mediated group call in that MUC room."
        // When present, we branch out of the P2P forwarding path and
        // act as the conference focus ourselves — minting a LiveKit
        // token, registering the participant, and replying with a
        // session-accept that carries the credentials + XEP-0298
        // `<conference-info isfocus='true'/>` marker.
        if let Some(muji_elem) = find_muji(jingle_elem) {
            let muji = match Muji::try_from(muji_elem) {
                Ok(m) => m,
                Err(err) => {
                    tracing::warn!(error = %err, "rejecting Muji-bearing Jingle with malformed <muji/>");
                    if is_setup {
                        crate::telemetry::call::record_call_setup_rejected(
                            CallSetupFailureReason::BadRequest,
                            ctx.tenant,
                        );
                    }
                    return error_reply(
                        iq,
                        DefinedCondition::BadRequest,
                        "malformed <muji/> element inside <jingle/>",
                    );
                }
            };
            if let Some(bound) = bound_followup {
                if muji
                    .room
                    .as_ref()
                    .and_then(|room| CallId::try_new(room.to_string()).ok())
                    .as_ref()
                    != Some(bound)
                {
                    return unknown_session_reply(iq);
                }
            }
            return self.handle_muji_jingle(iq, jingle, muji, peer, ctx, pending);
        }

        // XEP-0166 identifies every action after the session-initiate by
        // `sid`; XEP-0272 puts `<muji/>` only on the initiate. A plain
        // follow-up addressed to the mixer therefore resolves to its
        // room through the session recorded at session-initiate.
        if jingle.action != Action::SessionInitiate && peer.to_bare() == calls_mixer_jid(ctx.domain)
        {
            return self.handle_mixer_session_action(
                iq,
                jingle,
                ctx,
                bound_followup,
                pending.hangup,
            );
        }

        match jingle.action {
            Action::SessionInitiate => {
                // Rate-limit only session-initiate (creates a new SFU
                // registry entry + mints a JWT). Session-accept on an
                // existing initiate doesn't grow registry footprint
                // beyond what the matching initiate already paid for.
                let initiator_bare = ctx.full_jid.to_bare();
                if let Err(exceeded) = self
                    .session_initiate_rate_limit
                    .check_and_record(&initiator_bare)
                {
                    tracing::warn!(jid = %initiator_bare, %exceeded, "rate-limit dropped session-initiate");
                    crate::telemetry::call::record_call_setup_rejected(
                        CallSetupFailureReason::RateLimited,
                        ctx.tenant,
                    );
                    return error_reply(
                        iq,
                        DefinedCondition::PolicyViolation,
                        "session-initiate rate limit exceeded",
                    );
                }
                self.handle_session_negotiation(iq, jingle, peer, ctx, pending.admission)
            }
            Action::SessionAccept => {
                self.handle_session_negotiation(iq, jingle, peer, ctx, pending.admission)
            }
            // The terminate limiter is charged INSIDE the handler, only
            // on the authorized mutating branches: charging before
            // validation would let one resource exhaust the shared
            // bare-JID bucket with syntactically valid unknown-session
            // terminates and starve a legitimate hangup from another
            // resource of the same account (#1612 review round 8).
            Action::SessionTerminate => {
                self.handle_session_terminate(iq, jingle, peer, ctx, bound_followup, pending.hangup)
            }
            Action::SessionInfo
            | Action::TransportInfo
            | Action::ContentAdd
            | Action::ContentRemove
            | Action::ContentModify
            | Action::ContentAccept
            | Action::ContentReject
            | Action::TransportAccept
            | Action::TransportReject
            | Action::TransportReplace
            | Action::DescriptionInfo
            | Action::SecurityInfo => self.route_unchanged(iq, peer, ctx),
        }
    }
}

impl JingleHandler {
    /// Rewrite every Waddle LiveKit transport in the jingle stanza
    /// with a freshly-issued LiveKit join token for the responder,
    /// then forward to the responder. The server does NOT pre-ACK
    /// the requester — the responder's real client emits the
    /// `<iq type='result'/>` itself, per XEP-0166 §6.4.
    pub(in crate::protocol::handlers::jingle) fn handle_session_negotiation(
        &self,
        iq: &Iq,
        jingle: Jingle,
        peer: Jid,
        ctx: &StanzaContext<'_>,
        pending: Option<&mut Option<PreparedJingle>>,
    ) -> Vec<OutboundEvent> {
        let attempt =
            CallSetupAttempt::open(matches!(jingle.action, Action::SessionInitiate), ctx.tenant);
        let peer_full = match peer.clone().try_into_full() {
            Ok(full) => full,
            Err(_) => {
                attempt.failed(CallSetupFailureReason::BadRequest);
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "Jingle 'to' must be a full JID (resource required)",
                );
            }
        };
        let peer_identity = Identity::from_jid(peer_full);

        // Resolve the call initiator. `session-initiate` is scoped
        // to the authenticated sender. `session-accept` is addressed
        // back to the initiator, and XEP-0166 says non-initiate
        // actions SHOULD NOT carry `initiator`, so derive from `to`.
        let initiator_bare = match jingle.action {
            Action::SessionInitiate => match resolve_initiator(&jingle, ctx) {
                Ok(bare) => bare,
                Err(e) => {
                    attempt.failed(CallSetupFailureReason::NotAuthorized);
                    return e.into_reply(iq);
                }
            },
            Action::SessionAccept => peer.to_bare(),
            _ => ctx.full_jid.to_bare(),
        };
        if let Err(e) = validate_responder(&jingle, &jingle.action, ctx) {
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return e.into_reply(iq);
        }

        // Namespace the LiveKit room by the initiator's bare JID so
        // an attacker can't pick a sid that collides with a victim's
        // active call and have the server mint a join token scoped
        // to the victim's room.
        let call_id = match scoped_call_id(&initiator_bare, &jingle.sid.0) {
            Ok(c) => c,
            Err(_) => {
                attempt.failed(CallSetupFailureReason::BadRequest);
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "Jingle sid must be printable ASCII",
                );
            }
        };
        let self_identity = Identity::from_jid(ctx.full_jid.clone());
        let claimed_invite = if jingle.action == Action::SessionAccept {
            let mut pending = self.lock_pending_dm_invites();
            prune_expired_pending_dm_invites(&mut pending);
            match pending.get_mut(&call_id) {
                Some(invite)
                    if invite.claim.is_none()
                        && invite.matches_parties(&peer_identity, &self_identity) =>
                {
                    invite.claim = Some(uuid::Uuid::new_v4());
                    Some(invite.clone())
                }
                _ => {
                    attempt.failed(CallSetupFailureReason::NotAuthorized);
                    return error_reply(
                        iq,
                        DefinedCondition::Forbidden,
                        "Jingle responder was not invited to this call party",
                    );
                }
            }
        } else {
            None
        };

        let direct = DirectNegotiation {
            jingle,
            peer,
            peer_identity,
            self_identity,
            claimed_invite,
            binding_id: None,
        };
        if let Some(pending) = pending {
            // Validate every transport before admission can reserve a
            // binding. A negotiation without media cannot start a call.
            let invalid = direct
                .jingle
                .contents
                .iter()
                .find_map(|content| validate_transport_placeholder(content).err());
            let empty = direct.jingle.contents.is_empty();
            let sid = direct.jingle.sid.clone();
            let peer = direct.peer.clone();
            let prepared = PreparedJingle {
                handler: self.clone(),
                iq: iq.clone(),
                call_id,
                attempt: Some(attempt),
                kind: Some(PreparedJingleKind::Direct(direct)),
                grant: None,
            };
            if empty {
                prepared.fail(CallSetupFailureReason::BadRequest);
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "Jingle negotiation requires at least one content",
                );
            }
            if let Some(reason) = invalid {
                prepared.fail(reason.setup_failure_reason());
                return reason.into_error_reply(iq, &sid, &peer);
            }
            *pending = Some(prepared);
            return Vec::new();
        }

        let publication = self.finish_session_negotiation(
            iq,
            ctx,
            &call_id,
            attempt,
            direct,
            Admission::check(ctx),
        );
        if let Some(completion) = publication.direct_completion {
            completion.complete();
        }
        publication.events
    }

    fn finish_session_negotiation(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
        call_id: &CallId,
        attempt: CallSetupAttempt,
        direct: DirectNegotiation,
        admission: Admission<'_>,
    ) -> PreparedJinglePublication {
        let DirectNegotiation {
            mut jingle,
            peer,
            peer_identity,
            self_identity,
            claimed_invite,
            binding_id,
        } = direct;
        let correlation = CallCorrelationId::for_call(call_id);

        // The old provider removal may have no media SID yet. Hold any
        // replacement for that exact party until its writer has committed.
        let parties = self.sfu.direct_call_parties(call_id);
        if [&self_identity, &peer_identity].iter().any(|identity| {
            self.sfu.has_call_participant(call_id, identity) && !parties.contains(identity)
        }) {
            attempt.failed(CallSetupFailureReason::MediaPreparationFailed);
            return error_reply(
                iq,
                DefinedCondition::ServiceUnavailable,
                "the previous Jingle session is ending",
            )
            .into();
        }

        // The invite was checked and claimed before asynchronous admission;
        // do not mint if it expired or a newer initiate superseded it.
        if claimed_invite.as_ref().is_some_and(|invite| {
            invite.binding_id != binding_id
                || invite.is_expired(Instant::now())
                || !invite.current_claim(self, call_id)
        }) {
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle responder was superseded before this accept completed",
            )
            .into();
        }
        if self_identity.as_jid() != ctx.full_jid {
            if let Some(invite) = claimed_invite {
                invite.settle_claim(self, call_id, false);
            }
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle resource changed before publication",
            )
            .into();
        }

        // One join token per stanza, shared across contents (#1142).
        // 1:1 peers are symmetric, mutually-consenting participants:
        // full grants by construction, no role model applies.
        if let Err(reason) = rewrite_contents_transport(
            &mut jingle.contents,
            call_id,
            &correlation,
            &peer_identity,
            MediaCapabilities::direct_call_peer(),
            &*self.sfu,
            admission,
        ) {
            if let Some(invite) = claimed_invite {
                invite.settle_claim(self, call_id, false);
            }
            attempt.failed(reason.setup_failure_reason());
            // 1:1 P2P path: the requester addressed the
            // session-initiate to `peer`, so the Jingle-level
            // rejection must appear from that peer resource,
            // not from the requester back to itself.
            return reason.into_error_reply(iq, &jingle.sid, &peer).into();
        }

        if claimed_invite
            .as_ref()
            .is_some_and(|invite| !invite.current_claim(self, call_id))
        {
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle responder was superseded before this accept completed",
            )
            .into();
        }

        // Register the authenticated sender and, for the initial
        // invite, the addressed responder whose token was just minted.
        // The pending full-JID invite is the later session-accept
        // authorization proof; the SFU registry is accounting and
        // token revocation state only.
        self.sfu.register_call_participant(call_id, &self_identity);
        let invite_action = if jingle.action == Action::SessionInitiate {
            revoke_other_dm_participants(&*self.sfu, call_id, &self_identity, &peer_identity);
            self.sfu.register_call_participant(call_id, &peer_identity);
            let mut invite = PendingDmInvite::new(self_identity.clone(), peer_identity.clone());
            invite.binding_id = binding_id;
            Some(DirectInviteAction::Install(invite))
        } else {
            claimed_invite.map(DirectInviteAction::Claimed)
        };

        // Stamp the forwarded stanza's `from` with the authenticated
        // JID — never trust the client-supplied `iq.from`.
        let forwarded_elem: Element = jingle.into();
        let forwarded_iq = Iq::Set {
            from: Some(ctx.full_jid.clone().into()),
            to: Some(peer),
            id: iq.id().to_string(),
            payload: forwarded_elem,
        };

        PreparedJinglePublication {
            muji_completion: None,
            direct_completion: invite_action.map(|action| DirectPublicationCompletion {
                handler: self.clone(),
                call_id: call_id.clone(),
                action: Some(action),
            }),
            events: vec![OutboundEvent::RouteToConnection {
                jid: forwarded_iq
                    .to()
                    .cloned()
                    .unwrap_or_else(|| ctx.full_jid.clone().into()),
                stanza: Box::new(Stanza::Iq(Box::new(forwarded_iq))),
                call_setup: attempt.handed_to_router(),
            }],
        }
    }

    /// Handle a Muji-bearing Jingle stanza (XEP-0272 §Joining + a
    /// custom SFU-focus interpretation). Routes by `jingle.action`:
    ///
    /// - `session-initiate`: mint a LiveKit token for the calling
    ///   identity, register them with the SFU under the room JID
    ///   (`<muji room='…'/>` is authoritative — NOT `iq.to`, which
    ///   could theoretically be a different mixer alias), and reply
    ///   with a `session-accept` carrying the credentials and a
    ///   `<conference-info xmlns='urn:xmpp:coin:1' isfocus='true'/>`
    ///   marker per XEP-0298.
    /// - `session-terminate`: unregister the participant. Reply
    ///   `<iq type='result'/>` per XEP-0166 §6.7.
    /// - empty `session-info`: empty IQ result (XEP-0166 §6.6 ping);
    ///   any other `session-info` payload: `<feature-not-implemented/>`
    ///   + `<unsupported-info/>`.
    /// - `content-add`: IQ result, then a `content-reject` (the media
    ///   plane is fixed at session-initiate).
    /// - Anything else: `<feature-not-implemented/>` — transport-info
    ///   etc. aren't meaningful when the peer is a focus that brokers
    ///   tokens.
    ///
    /// Follow-ups carry the `sid` but, per XEP-0272, no `<muji/>`;
    /// those are resolved to their room by
    /// [`JingleHandler::handle_mixer_session_action`].
    fn handle_muji_jingle(
        &self,
        iq: &Iq,
        jingle: Jingle,
        muji: Muji,
        peer: Jid,
        ctx: &StanzaContext<'_>,
        pending: PendingJingle<'_>,
    ) -> Vec<OutboundEvent> {
        // The mixer JID is `calls.<server-domain>`. Reject Muji
        // sessions addressed elsewhere so a malicious client can't
        // route a Muji session-initiate through a different
        // server-side component and pick up tokens.
        let attempt =
            CallSetupAttempt::open(matches!(jingle.action, Action::SessionInitiate), ctx.tenant);
        let expected_mixer = calls_mixer_jid(ctx.domain);
        if peer.to_bare() != expected_mixer {
            attempt.failed(CallSetupFailureReason::BadRequest);
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Muji Jingle sessions must be addressed to the calls mixer JID",
            );
        }

        if jingle.action == Action::SessionInitiate {
            // Same rate limit as 1:1 session-initiate, and for the
            // same reason: a Muji initiate mints a JWT and grows the
            // SFU registry. It costs strictly more than the 1:1 case
            // since #1445 — an initiate for a room this replica does
            // not own also buys a claim-store lookup and a cross-node
            // relay — so the unlimited Muji branch would be the
            // cheapest amplification primitive in the call path.
            let initiator_bare = ctx.full_jid.to_bare();
            if let Err(exceeded) = self
                .session_initiate_rate_limit
                .check_and_record(&initiator_bare)
            {
                tracing::warn!(
                    jid = %initiator_bare,
                    %exceeded,
                    "rate-limit dropped Muji session-initiate"
                );
                attempt.failed(CallSetupFailureReason::RateLimited);
                return error_reply(
                    iq,
                    DefinedCondition::PolicyViolation,
                    "session-initiate rate limit exceeded",
                );
            }
            // XEP-0166 §7.1 spoofing defense: when present on
            // session-initiate, `initiator` must match the
            // authenticated session. Non-initiate actions should not
            // carry it, so we ignore it there per the XEP.
            if let Err(e) = resolve_muji_initiator(&jingle, ctx) {
                if let Some(room_jid) = muji.room.as_ref() {
                    record_sfu_token_authorization_denial(room_jid, &ctx.full_jid.to_bare());
                }
                attempt.failed(CallSetupFailureReason::NotAuthorized);
                return e.into_reply(iq);
            }
        }

        let Some(room_jid) = muji.room.clone() else {
            attempt.failed(CallSetupFailureReason::BadRequest);
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Muji <muji/> child inside <jingle/> requires the 'room' attribute",
            );
        };

        // The `<muji room='…'/>` JID must point at a MUC room on
        // the tenant's configured MUC service. Without
        // this check a local user could mint a LiveKit token whose
        // SFU room id is `victim@muc.other.example`, polluting our
        // LiveKit namespace with arbitrary attacker-supplied call
        // ids and (worse) registering themselves into a participant
        // registry keyed by a foreign room jid that local presence
        // pumps may join later. The federation guard above is a
        // peer-JID gate; this is a payload gate.
        if !is_local_muji_room(&room_jid, ctx) {
            attempt.failed(CallSetupFailureReason::BadRequest);
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Muji room JID must reference a MUC room on this server",
            );
        }

        self.dispatch_muji_action(iq, jingle, room_jid, ctx, attempt, pending)
    }

    /// Resolve a plain (`<muji/>`-less) follow-up to the mixer through
    /// the session recorded at session-initiate, then run it through
    /// the same action dispatch a `<muji/>`-bearing stanza gets.
    fn handle_mixer_session_action(
        &self,
        iq: &Iq,
        jingle: Jingle,
        ctx: &StanzaContext<'_>,
        bound_followup: Option<&CallId>,
        hangup: Option<&mut PendingHangup>,
    ) -> Vec<OutboundEvent> {
        let Some(room_jid) = self.resolve_mixer_session(ctx.full_jid, &jingle.sid.0) else {
            return unknown_session_reply(iq);
        };
        if bound_followup
            .is_some_and(|bound| CallId::try_new(room_jid.to_string()).ok().as_ref() != Some(bound))
        {
            return unknown_session_reply(iq);
        }
        self.dispatch_muji_action(
            iq,
            jingle,
            room_jid,
            ctx,
            CallSetupAttempt::open(false, ctx.tenant),
            PendingJingle {
                admission: None,
                hangup,
            },
        )
    }

    /// The room of the live mixer session `(full_jid, sid)`, or `None`
    /// when no such session is recorded or its SFU registration is gone
    /// or now belongs to a different `sid` (a rejoin supersedes it). Dead
    /// rows are dropped on the way.
    fn resolve_mixer_session(&self, full_jid: &jid::FullJid, sid: &str) -> Option<BareJid> {
        let key = (full_jid.clone(), sid.to_owned());
        let room = self.lock_mixer_sessions().get(&key).cloned()?;
        let live = CallId::try_new(room.to_string()).is_ok_and(|call_id| {
            let identity = Identity::from_jid(full_jid.clone());
            self.sfu.has_call_participant(&call_id, &identity)
                && self
                    .sfu
                    .participant_session_binding(&call_id, &identity)
                    .is_none_or(|bound| {
                        SessionBinding::try_new(sid.to_owned()).is_ok_and(|s| s == bound)
                    })
        });
        if live {
            Some(room)
        } else {
            self.lock_mixer_sessions().remove(&key);
            None
        }
    }

    fn record_mixer_session(&self, full_jid: &jid::FullJid, sid: &str, room: &BareJid) {
        let mut sessions = self.lock_mixer_sessions();
        if sessions.len() >= MIXER_SESSION_PRUNE_THRESHOLD {
            sessions.retain(|(jid, _), room| {
                CallId::try_new(room.to_string()).is_ok_and(|call_id| {
                    self.sfu
                        .has_call_participant(&call_id, &Identity::from_jid(jid.clone()))
                })
            });
        }
        sessions.insert((full_jid.clone(), sid.to_owned()), room.clone());
    }

    fn forget_mixer_session(&self, full_jid: &jid::FullJid, sid: &str, room: &BareJid) {
        let mut sessions = self.lock_mixer_sessions();
        let key = (full_jid.clone(), sid.to_owned());
        if sessions.get(&key) == Some(room) {
            sessions.remove(&key);
        }
    }

    fn lock_mixer_sessions(&self) -> MutexGuard<'_, HashMap<MixerSessionKey, BareJid>> {
        self.mixer_sessions
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }

    /// Dispatch an action on an accepted Muji session whose room is
    /// known (from `<muji room/>` or from the recorded session).
    fn dispatch_muji_action(
        &self,
        iq: &Iq,
        jingle: Jingle,
        room_jid: BareJid,
        ctx: &StanzaContext<'_>,
        attempt: CallSetupAttempt,
        pending: PendingJingle<'_>,
    ) -> Vec<OutboundEvent> {
        match jingle.action {
            Action::SessionInitiate => self.handle_muji_session_initiate(
                iq,
                jingle,
                room_jid,
                ctx,
                attempt,
                pending.admission,
            ),
            // The terminate limiter is charged INSIDE the handler on the
            // authorized mutating branch only (#1612 review round 10):
            // charging before `has_call_participant` would let bogus
            // unknown-session terminates exhaust the shared bare-JID
            // bucket and starve a legitimate hangup from another
            // resource of the same account.
            Action::SessionTerminate => {
                self.handle_muji_session_terminate(iq, jingle, room_jid, ctx, pending.hangup)
            }
            _ => {
                let initiator_bare = ctx.full_jid.to_bare();
                if let Err(exceeded) = self
                    .muji_action_rate_limit
                    .check_and_record(&initiator_bare)
                {
                    tracing::warn!(
                        jid = %initiator_bare,
                        %exceeded,
                        "rate-limit dropped Muji non-initiate action"
                    );
                    crate::telemetry::call::increment_call_control_rate_limited(
                        CallControlRateLimitedSurface::MujiAction,
                    );
                    return error_reply(
                        iq,
                        DefinedCondition::PolicyViolation,
                        "Muji action rate limit exceeded",
                    );
                }
                match jingle.action {
                    Action::SessionInfo => self.handle_muji_session_info(iq, &jingle, ctx),
                    Action::ContentAdd => self.handle_muji_content_add(iq, jingle, ctx),
                    _ => error_reply(
                        iq,
                        DefinedCondition::FeatureNotImplemented,
                        "the Muji mixer does not negotiate this Jingle action",
                    ),
                }
            }
        }
    }

    /// Build the session-accept that replies to a Muji
    /// `session-initiate`. The CallId is the room JID itself (one
    /// SFU room per MUC room — every occupant who joins the call
    /// lands in the same LiveKit room), NOT `scoped_call_id`. That's
    /// the deliberate semantic difference from the 1:1 path.
    pub(in crate::protocol::handlers::jingle) fn handle_muji_session_initiate(
        &self,
        iq: &Iq,
        jingle: Jingle,
        room_jid: BareJid,
        ctx: &StanzaContext<'_>,
        attempt: CallSetupAttempt,
        pending: Option<&mut Option<PreparedJingle>>,
    ) -> Vec<OutboundEvent> {
        // XEP-0166 §7.2 requires at least one content definition,
        // including when XEP-0272 associates the session with a room.
        // Reject before token issuance can replace an existing binding.
        if jingle.contents.is_empty() {
            attempt.failed(CallSetupFailureReason::BadRequest);
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Muji session-initiate requires at least one content definition",
            );
        }
        // XEP-0166 §7.2: at least one content of a session-initiate MUST
        // have disposition "session"; otherwise the responder (this
        // mixer) MUST return <bad-request/>.
        if !jingle
            .contents
            .iter()
            .any(|content| content.disposition == Disposition::Session)
        {
            attempt.failed(CallSetupFailureReason::BadRequest);
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Muji session-initiate requires at least one content with disposition \"session\"",
            );
        }
        let call_id = match CallId::try_new(room_jid.to_string()) {
            Ok(c) => c,
            Err(_) => {
                attempt.failed(CallSetupFailureReason::BadRequest);
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "Muji room JID could not be normalised into a SFU call id",
                );
            }
        };
        // #1608: every ACCEPTED Muji session must be protected by the
        // stale-terminate sid gate, so an initiate whose sid cannot
        // become a binding (blank, or over the 256-byte cap —
        // `xmpp_parsers` puts no length limit on Jingle sids) is
        // rejected before any token is minted or registry state
        // touched. Accepting it unbound would leave exactly one
        // participant whose live call an old queued terminate could
        // still tear down.
        let session = match SessionBinding::try_new(jingle.sid.0.clone()) {
            Ok(session) => session,
            Err(_) => {
                attempt.failed(CallSetupFailureReason::BadRequest);
                return error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "Muji session-initiate sid must be non-blank and at most 256 bytes",
                );
            }
        };
        // Identity is the authenticated full JID. A Muji
        // session-initiate from alice@waddle.test/desktop mints a
        // token for THAT resource specifically, so alice/mobile
        // joining the same call gets her own token under her own
        // identity — multi-resource correct.
        let identity = Identity::from_jid(ctx.full_jid.clone());

        // Rewrite the contents' transports with ONE issued token
        // shared across every content (#1142): LiveKit's identity
        // model is "one identity per participant"; the audio/video
        // split lives below the LiveKit layer.
        // Mixer JID becomes the `from` of any session-terminate
        // we emit per XEP-0166 §10.2 — the conference focus is the
        // source of the rejection, not the requester.
        let mixer_jid: Jid = calls_mixer_jid(ctx.domain).into();
        // Grants come from the websocket layer's Muji gate, which
        // derived them from the sender's current XEP-0045 role at
        // authorization time. Absence means this Muji IQ reached the
        // mint through a dispatch route that never ran the gate, so no
        // authorization decision exists for it. Refuse outright rather
        // than minting a listen-only token: a subscribe-capable JWT
        // still admits the holder to the room's media and would let an
        // unverified caller listen in.
        if ctx.media_capabilities.is_none() {
            record_sfu_token_authorization_denial(&room_jid, &ctx.full_jid.to_bare());
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Muji join was not authorized: no MUC membership decision accompanied this request",
            );
        }
        let Some(occupant_session) = ctx.occupant_session else {
            attempt.failed(CallSetupFailureReason::MembershipCheckFailed);
            return error_reply(iq, DefinedCondition::InternalServerError, "internal error");
        };
        for content in &jingle.contents {
            if let Err(reason) = validate_transport_placeholder(content) {
                attempt.failed(reason.setup_failure_reason());
                return reason.into_error_reply(iq, &jingle.sid, &mixer_jid);
            }
        }
        let room = MujiNegotiation {
            jingle,
            room_jid,
            session,
            identity,
            occupant_session,
        };
        if let Some(pending) = pending {
            *pending = Some(PreparedJingle {
                handler: self.clone(),
                iq: iq.clone(),
                call_id,
                attempt: Some(attempt),
                kind: Some(PreparedJingleKind::Muji(room)),
                grant: None,
            });
            return Vec::new();
        }
        let publication = self.finish_muji_session_initiate(
            iq,
            ctx,
            &call_id,
            attempt,
            room,
            Admission::check(ctx),
        );
        if let Some(completion) = publication.muji_completion {
            completion.complete();
        }
        publication.events
    }

    fn finish_muji_session_initiate(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
        call_id: &CallId,
        attempt: CallSetupAttempt,
        room: MujiNegotiation,
        admission: Admission<'_>,
    ) -> PreparedJinglePublication {
        let MujiNegotiation {
            mut jingle,
            room_jid,
            session,
            identity,
            occupant_session,
        } = room;
        if identity.as_jid() != ctx.full_jid || ctx.occupant_session != Some(occupant_session) {
            attempt.failed(CallSetupFailureReason::MembershipCheckFailed);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "occupant session changed before token publication",
            )
            .into();
        }
        let Some(capabilities) = ctx.media_capabilities else {
            attempt.failed(CallSetupFailureReason::NotAuthorized);
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Muji join was not authorized",
            )
            .into();
        };
        let Some(expected) = ctx.participant_registration else {
            attempt.failed(CallSetupFailureReason::MembershipCheckFailed);
            return error_reply(
                iq,
                DefinedCondition::InternalServerError,
                "missing SFU authorization context",
            )
            .into();
        };
        let correlation = CallCorrelationId::for_call(call_id);
        let mixer_jid: Jid = calls_mixer_jid(ctx.domain).into();
        let grant = match admission.grant(&*self.sfu, call_id, &identity) {
            Ok(grant) => grant,
            Err(denial) => {
                record_sfu_token_denial(call_id, &identity, denial);
                attempt.failed(calls_denial_failure_reason(denial));
                return calls_denial_reply(iq, denial).into();
            }
        };
        match self.sfu.issue_join_token_with_session(
            &grant,
            capabilities,
            SessionPublication {
                session: &session,
                occupant: occupant_session,
                expected,
            },
        ) {
            Ok(Some(token)) => {
                record_sfu_token_minted(call_id, &correlation, &identity, capabilities);
                apply_issued_transport(&mut jingle.contents, token);
            }
            Ok(None) => {
                attempt.failed(CallSetupFailureReason::MembershipCheckFailed);
                return error_reply(
                    iq,
                    DefinedCondition::Forbidden,
                    "occupant session changed during authorization; please retry",
                )
                .into();
            }
            Err(error) => {
                record_sfu_token_mint_failure(call_id, &correlation, &identity, &error);
                attempt.failed(RewriteError::SfuFailed.setup_failure_reason());
                return RewriteError::SfuFailed
                    .into_error_reply(iq, &jingle.sid, &mixer_jid)
                    .into();
            }
        }

        // XEP-0166 §6.3 ack: respond to the session-initiate IQ
        // with an EMPTY IQ result IMMEDIATELY. The session-accept
        // is then delivered as a SEPARATE server-initiated
        // `<iq type='set'>` stanza per the same section. Bundling
        // accept and ack in one stanza is non-conformant to §6.3
        // and breaks interop with strict Muji peers.
        let ack = Iq::Result {
            from: iq.to().cloned(),
            to: iq.from().cloned(),
            id: iq.id().to_string(),
            payload: None,
        };

        // Build the session-accept `<jingle/>` Element explicitly
        // to control child ordering: XEP-0272 §Joining shows
        // `<muji>` as the FIRST child of `<jingle/>`, BEFORE any
        // `<content/>`. Going through `Jingle::into()` would
        // serialise contents first and force us to append the
        // `<muji/>` / `<conference-info/>` at the tail —
        // non-conformant with the XEP example. Constructing the
        // element directly here keeps the wire shape strictly
        // matching the spec.
        let responder: Jid = calls_mixer_jid(ctx.domain).into();
        let mut jingle_builder = Element::builder("jingle", NS_JINGLE)
            .attr(
                minidom::rxml::xml_ncname!("action").to_owned(),
                "session-accept",
            )
            .attr(
                minidom::rxml::xml_ncname!("sid").to_owned(),
                jingle.sid.0.as_str(),
            )
            .attr(
                minidom::rxml::xml_ncname!("responder").to_owned(),
                responder.to_string(),
            );
        // 1. `<muji room='…'/>` first per XEP-0272 §Joining example.
        let room_for_session = room_jid.clone();
        let jingle_sid = jingle.sid.0.clone();
        jingle_builder = jingle_builder.append(Muji::for_room(room_jid).to_element());
        // 2. XEP-0298 "Creating a conference call" focus marker — also a direct child of
        //    `<jingle/>`. Stamped on the accept so the client can
        //    distinguish this from a P2P session-accept (a normal
        //    peer would never set `isfocus='true'`).
        jingle_builder = jingle_builder.append(
            Element::builder("conference-info", NS_COIN)
                .attr(minidom::rxml::xml_ncname!("isfocus").to_owned(), "true")
                .build(),
        );
        // 3. Then the rewritten `<content/>` children carrying the
        //    issued LiveKit transport.
        for content in jingle.contents {
            jingle_builder = jingle_builder.append(Element::from(content));
        }
        let accept_elem = jingle_builder.build();

        // Server-initiated session-accept as a SEPARATE IQ-set per
        // XEP-0166 §6.3. The client ACKs it with an empty IQ
        // result of its own; that ack is silently discarded by
        // the server's IQ dispatcher (no state machine needed —
        // the SFU registration already happened atomically with
        // the session-initiate above).
        let session_accept_id = format!("muji-accept-{}", uuid::Uuid::new_v4());
        let session_accept = Iq::Set {
            from: Some(responder),
            to: Some(ctx.full_jid.clone().into()),
            id: session_accept_id,
            payload: accept_elem,
        };

        self.record_mixer_session(ctx.full_jid, &jingle_sid, &room_for_session);
        PreparedJinglePublication {
            muji_completion: Some(MujiPublicationCompletion(Some(attempt))),
            direct_completion: None,
            events: vec![
                OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(ack)))),
                OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(session_accept)))),
            ],
        }
    }

    pub(in crate::protocol::handlers::jingle) fn handle_muji_session_terminate(
        &self,
        iq: &Iq,
        jingle: Jingle,
        room_jid: BareJid,
        ctx: &StanzaContext<'_>,
        hangup: Option<&mut PendingHangup>,
    ) -> Vec<OutboundEvent> {
        // Same CallId derivation as session-initiate so the
        // unregister matches the original registration.
        if let Ok(call_id) = CallId::try_new(room_jid.to_string()) {
            let sender_identity = Identity::from_jid(ctx.full_jid.clone());
            if !self.sfu.has_call_participant(&call_id, &sender_identity) {
                return unknown_session_reply(iq);
            }
            // #1608: the registration is room-scoped, but teardown
            // must be session-scoped. A terminate whose sid differs
            // from the binding recorded at session-initiate is a
            // stale leftover of a PREVIOUS call in this room (e.g. a
            // deferred client flush landing after a rejoin) and gets
            // unknown-session instead of ending the live session. An
            // unbound registration (webhook-restored, or a stub that
            // does not track bindings) accepts any sid, as before.
            // `presented = None` (a sid too pathological to bind) can
            // never match a bound session.
            let presented = SessionBinding::try_new(jingle.sid.0.clone()).ok();
            let bound = self
                .sfu
                .participant_session_binding(&call_id, &sender_identity);
            if let Some(bound) = bound {
                if presented.as_ref() != Some(&bound) {
                    // Advisory pre-check so the stale rejection stays
                    // uncharged (it must not starve a legitimate
                    // hangup). Debug, not warn: the sid is
                    // client-controlled and this path is uncharged, so
                    // per-stanza warn events would be an amplification
                    // vector; the client-visible unknown-session reply
                    // is the operational signal.
                    let stale_sid_prefix: String = jingle.sid.0.chars().take(32).collect();
                    tracing::debug!(
                        room = %room_jid,
                        sender = %ctx.full_jid,
                        %stale_sid_prefix,
                        stale_sid_len = jingle.sid.0.len(),
                        "refusing stale-sid Muji session-terminate for a live session"
                    );
                    return unknown_session_reply(iq);
                }
            }
            // Charge only the authorized mutating teardown (#1612
            // review round 10): unknown-session rejections above stay
            // uncharged, so bogus terminates cannot exhaust the shared
            // bare-JID budget. The websocket layer's own bucket only
            // covers the cross-node relay path; locally-owned rooms
            // are bounded here.
            if let Some(reply) = self.check_terminate_rate_limit(iq, ctx) {
                return reply;
            }
            // The sid pre-check above and this removal are NOT one lock: a
            // concurrent initiate can rebind the registration between them.
            // Connection-originated Muji carries the occupant generation and
            // the atomic unregister is gated on BOTH the generation (a
            // registration rebound to a different generation is untouched)
            // and the presented sid (#1608: the same connection re-initiating
            // under a new sid is untouched too). An unbound (restored)
            // registration is torn down: this terminate comes from the live
            // connection. Server-originated callers without a generation
            // retain the session-scoped (sid) policy.
            let teardown = match ctx.occupant_session {
                Some(occupant) => self.sfu.unregister_call_participant_if_occupant_matches(
                    &call_id,
                    &sender_identity,
                    occupant,
                    waddle_sfu::UnboundOccupantPolicy::TearDown,
                    waddle_sfu::SidEvidence::Presented(presented.as_ref()),
                    None,
                ),
                None => self.sfu.unregister_call_participant_if_session_matches(
                    &call_id,
                    &sender_identity,
                    presented.as_ref(),
                    None,
                ),
            };
            let SessionScopedTeardown::Applied(result) = teardown else {
                return unknown_session_reply(iq);
            };
            if let Some(hold) = hangup {
                hold.capture(result);
                let handler = self.clone();
                let sender = ctx.full_jid.clone();
                let sid = jingle.sid.0.clone();
                hold.finish = Some(Box::new(move || {
                    if !handler.sfu.has_call_participant(&call_id, &sender_identity) {
                        handler.forget_mixer_session(&sender, &sid, &room_jid);
                    }
                }));
            } else {
                self.forget_mixer_session(ctx.full_jid, &jingle.sid.0, &room_jid);
            }
        }
        // Empty IQ result per XEP-0166 §6.7.
        let mixer: Jid = calls_mixer_jid(ctx.domain).into();
        let reply = Iq::Result {
            from: Some(mixer),
            to: Some(ctx.full_jid.clone().into()),
            id: iq.id().to_string(),
            payload: None,
        };
        vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
            reply,
        ))))]
    }

    /// Empty IQ result from the mixer to the sender of `iq`.
    fn mixer_ack(iq: &Iq, ctx: &StanzaContext<'_>) -> Vec<OutboundEvent> {
        let reply = Iq::Result {
            from: Some(calls_mixer_jid(ctx.domain).into()),
            to: Some(ctx.full_jid.clone().into()),
            id: iq.id().to_string(),
            payload: None,
        };
        vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
            reply,
        ))))]
    }

    /// XEP-0166 §6.6: an empty `session-info` for an active session
    /// "MUST" be answered with an empty IQ result (a session-vitality
    /// ping). A payload the mixer does not understand gets
    /// `<feature-not-implemented/>` + `<unsupported-info/>`.
    fn handle_muji_session_info(
        &self,
        iq: &Iq,
        jingle: &Jingle,
        ctx: &StanzaContext<'_>,
    ) -> Vec<OutboundEvent> {
        let has_payload = jingle
            .other
            .iter()
            .any(|child| !(child.name() == "muji" && child.ns() == crate::xep::xep0272::NS_MUJI));
        if !has_payload {
            return Self::mixer_ack(iq, ctx);
        }
        let mut error = StanzaError::new(
            ErrorType::Modify,
            DefinedCondition::FeatureNotImplemented,
            "en",
            "unsupported session-info payload",
        );
        error.other = Some(
            Element::builder("unsupported-info", crate::xep::xep0166::NS_JINGLE_ERRORS).build(),
        );
        let reply = Iq::Error {
            from: iq.to().cloned(),
            to: iq.from().cloned(),
            id: iq.id().to_string(),
            error,
            payload: None,
        };
        vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
            reply,
        ))))]
    }

    /// XEP-0166 §7.2 content-add: the recipient "MUST send a
    /// content-accept ... if not, it MUST send a content-reject". The
    /// mixer's media plane is fixed at session-initiate (one LiveKit
    /// identity per participant), so it acknowledges the IQ and then
    /// rejects the added content with a separate content-reject.
    fn handle_muji_content_add(
        &self,
        iq: &Iq,
        jingle: Jingle,
        ctx: &StanzaContext<'_>,
    ) -> Vec<OutboundEvent> {
        let mut reject = Jingle::new(Action::ContentReject, jingle.sid);
        for content in jingle.contents {
            reject = reject.add_content(Content::new(content.creator, content.name));
        }
        let mixer: Jid = calls_mixer_jid(ctx.domain).into();
        let reject_iq = Iq::Set {
            from: Some(mixer),
            to: Some(ctx.full_jid.clone().into()),
            id: format!("muji-content-reject-{}", uuid::Uuid::new_v4()),
            payload: Element::from(reject),
        };
        let mut events = Self::mixer_ack(iq, ctx);
        events.push(OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
            reject_iq,
        )))));
        events
    }

    fn end_direct_call(
        &self,
        call_id: &CallId,
        participants: &[&Identity],
        hangup: Option<&mut PendingHangup>,
    ) {
        let mut hangup = hangup;
        // Withdraw the authority to accept under the same authorization
        // turn, before any writer can block or the caller can cancel its
        // receipt. Delayed cleanup must never remove a later invitation.
        self.lock_pending_dm_invites().remove(call_id);
        for identity in participants {
            let result = self
                .sfu
                .unregister_call_participant(call_id, identity, None);
            if let Some(hold) = hangup.as_deref_mut() {
                hold.capture(result);
            }
        }
    }

    /// Handle a 1:1 `session-terminate` (#1131).
    ///
    /// Authorization is on the SENDER's call membership — requiring
    /// the addressed peer to still be registered meant a survivor
    /// whose peer had already been swept (crashed client cleaned up
    /// via the LiveKit webhook or the reconciler) got `<forbidden/>`
    /// and NO cleanup: their registration and un-revoked JTIs
    /// lingered until reconciliation.
    ///
    /// Resolution order over the two sid-scoped call-id candidates
    /// (`<sender-bare>::<sid>`, `<peer-bare>::<sid>`):
    ///
    /// 1. Both sender and peer registered → unregister both (revoking
    ///    their JTIs) and forward the terminate to the peer, whose
    ///    client acks per XEP-0166 §6.7.
    /// 2. Sender is the ONLY remaining registered party (survivor
    ///    terminate) → unregister the sender and ack the IQ on the
    ///    departed peer's behalf — the peer is gone, so there is
    ///    nobody left to forward to.
    /// 3. A candidate call still has participants but the sender+peer
    ///    pairing is not among them → `<forbidden/>`: a third party
    ///    (or a revoked/superseded responder) must not tear down or
    ///    probe someone else's call.
    /// 4. No candidate call exists at all (duplicate terminate,
    ///    terminate glare, long-dead session) → `<item-not-found/>` +
    ///    `<unknown-session/>` per the XEP-0166 error table — never
    ///    `<forbidden/>`, and idempotent (no state is touched).
    pub(in crate::protocol::handlers::jingle) fn handle_session_terminate(
        &self,
        iq: &Iq,
        jingle: Jingle,
        peer: Jid,
        ctx: &StanzaContext<'_>,
        bound_followup: Option<&CallId>,
        hangup: Option<&mut PendingHangup>,
    ) -> Vec<OutboundEvent> {
        let Ok(peer_full) = peer.clone().try_into_full() else {
            return error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Jingle 'to' must be a full JID (resource required)",
            );
        };
        let ctx_bare = ctx.full_jid.to_bare();
        let peer_bare = peer.to_bare();
        let sender_identity = Identity::from_jid(ctx.full_jid.clone());
        let peer_identity = Identity::from_jid(peer_full);

        let candidates: Vec<CallId> = [ctx_bare, peer_bare]
            .into_iter()
            .filter_map(|initiator_bare| scoped_call_id(&initiator_bare, &jingle.sid.0).ok())
            .filter(|candidate| bound_followup.is_none_or(|bound| candidate == bound))
            .collect();

        // Case 1: the fully-live session — both parties registered.
        if let Some(call_id) = candidates.iter().find(|call_id| {
            let parties = self.sfu.direct_call_parties(call_id);
            parties.contains(&sender_identity) && parties.contains(&peer_identity)
        }) {
            // Charge the limiter only now that this is a validated,
            // mutating teardown of the sender's own session.
            if let Some(reply) = self.check_terminate_rate_limit(iq, ctx) {
                return reply;
            }
            self.end_direct_call(call_id, &[&sender_identity, &peer_identity], hangup);
            return self.route_unchanged(iq, peer, ctx);
        }

        // Case 2: survivor terminate — the peer's registration is
        // gone (webhook / reconciler sweep) and the sender is the
        // only remaining party. Unregister the sender (revoking its
        // JTIs) and ack per XEP-0166 §6.7 on the departed peer's
        // behalf.
        if let Some(call_id) = candidates.iter().find(|call_id| {
            let participants = self.sfu.direct_call_parties(call_id);
            !participants.is_empty() && participants.iter().all(|p| p == &sender_identity)
        }) {
            // Same charge point as case 1: an authorized survivor
            // teardown that will mutate registry state.
            if let Some(reply) = self.check_terminate_rate_limit(iq, ctx) {
                return reply;
            }
            self.end_direct_call(call_id, &[&sender_identity], hangup);
            return terminate_ack(iq);
        }

        // Case 3: some candidate call is live but the sender+peer
        // pairing is not part of it — a third party or a superseded
        // responder probing/terminating someone else's call.
        if candidates
            .iter()
            .any(|call_id| !self.sfu.participants_for_call(call_id).is_empty())
        {
            return error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle terminator is not a participant in this call",
            );
        }

        // Case 4: fully-unknown session — XEP-0166 unknown-session.
        unknown_session_reply(iq)
    }

    /// Forward the stanza verbatim with a sanitised `from` so the
    /// authenticated session is the only thing the peer sees as the
    /// sender. Used for transport-info, session-info, content-* and
    /// the like that don't need server mediation.
    pub(in crate::protocol::handlers::jingle) fn route_unchanged(
        &self,
        iq: &Iq,
        peer: Jid,
        ctx: &StanzaContext<'_>,
    ) -> Vec<OutboundEvent> {
        forward_to_peer(iq, peer, ctx.full_jid)
    }

    pub(in crate::protocol::handlers::jingle) fn lock_pending_dm_invites(
        &self,
    ) -> MutexGuard<'_, HashMap<CallId, PendingDmInvite>> {
        self.pending_dm_invites
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }

    pub(in crate::protocol::handlers::jingle) fn check_terminate_rate_limit(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
    ) -> Option<Vec<OutboundEvent>> {
        let initiator_bare = ctx.full_jid.to_bare();
        match self.terminate_rate_limit.check_and_record(&initiator_bare) {
            Ok(_) => None,
            Err(exceeded) => {
                tracing::warn!(
                    jid = %initiator_bare,
                    %exceeded,
                    "rate-limit dropped session-terminate"
                );
                crate::telemetry::call::increment_call_control_rate_limited(
                    CallControlRateLimitedSurface::Terminate,
                );
                Some(error_reply(
                    iq,
                    DefinedCondition::PolicyViolation,
                    "session-terminate rate limit exceeded",
                ))
            }
        }
    }
}

#[derive(Debug)]
pub(in crate::protocol::handlers::jingle) enum InitiatorError {
    InitiatorMismatch,
    ResponderMismatch,
}

impl InitiatorError {
    pub(in crate::protocol::handlers::jingle) fn into_reply(self, iq: &Iq) -> Vec<OutboundEvent> {
        match self {
            Self::InitiatorMismatch => error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle initiator must match the authenticated session",
            ),
            Self::ResponderMismatch => error_reply(
                iq,
                DefinedCondition::Forbidden,
                "Jingle responder must match the authenticated session",
            ),
        }
    }
}

/// Verify the Jingle stanza's `initiator` attribute is consistent
/// with the authenticated session and return the initiator's bare
/// JID used to derive the SFU call-id.
pub(in crate::protocol::handlers::jingle) fn resolve_initiator(
    jingle: &Jingle,
    ctx: &StanzaContext<'_>,
) -> Result<BareJid, InitiatorError> {
    let ctx_bare = ctx.full_jid.to_bare();
    // The initiator attribute MAY be present (XEP-0166 §7.1); if so
    // it must name the authenticated full JID. A same-bare but
    // different-resource initiator would let alice/mobile mint or
    // forward a call as alice/desktop.
    let authenticated = Jid::from(ctx.full_jid.clone());
    match jingle.initiator.as_ref() {
        Some(declared) if declared != &authenticated => Err(InitiatorError::InitiatorMismatch),
        _ => Ok(ctx_bare),
    }
}

pub(in crate::protocol::handlers::jingle) fn validate_responder(
    jingle: &Jingle,
    action: &Action,
    ctx: &StanzaContext<'_>,
) -> Result<(), InitiatorError> {
    if *action != Action::SessionAccept {
        return Ok(());
    }
    let authenticated = Jid::from(ctx.full_jid.clone());
    match jingle.responder.as_ref() {
        Some(declared) if declared == &authenticated => Ok(()),
        Some(_) => Err(InitiatorError::ResponderMismatch),
        None => Ok(()),
    }
}

/// Muji uses the same XEP-0166 initiator rule as 1:1 Jingle when
/// the attribute is present: it must name the authenticated full
/// JID. The attribute is still optional on session-initiate, so an
/// omitted value resolves to the authenticated session.
pub(in crate::protocol::handlers::jingle) fn resolve_muji_initiator(
    jingle: &Jingle,
    ctx: &StanzaContext<'_>,
) -> Result<BareJid, InitiatorError> {
    let ctx_full = Jid::from(ctx.full_jid.clone());
    match jingle.initiator.as_ref() {
        Some(declared) if declared == &ctx_full => Ok(ctx.full_jid.to_bare()),
        Some(_) => Err(InitiatorError::InitiatorMismatch),
        None => Ok(ctx.full_jid.to_bare()),
    }
}

/// The 1:1 LiveKit room name: `{initiator_bare}::{sid}`.
///
/// The chat client re-derives this format (`dmCallRoomName` in
/// `chat/src/lib/calls/call-correlation.ts`) so lifecycle events for
/// calls that never connected still carry the shared correlation id —
/// changing this format requires changing the client twin, and the
/// cross-pinned digest tests on both sides fail until they agree.
pub fn scoped_call_id(initiator_bare: &BareJid, sid: &str) -> Result<CallId, SfuError> {
    CallId::try_new(format!("{}::{}", initiator_bare, sid))
}

pub(in crate::protocol::handlers::jingle) enum RewriteError {
    UnsupportedTransport,
    InvalidWaddleTransport(TransportParseError),
    ClientSuppliedIssuedTransport,
    SfuFailed,
    /// The requester's tenant policy refuses the join token.
    CallsDenied(CallsDenial),
}

impl RewriteError {
    /// Bucket this rewrite failure into the closed call-setup failure
    /// taxonomy (#1452). Keeps the success-rate reasons independent of
    /// the wire-shape the error maps to.
    pub(in crate::protocol::handlers::jingle) fn setup_failure_reason(
        &self,
    ) -> CallSetupFailureReason {
        match self {
            Self::UnsupportedTransport | Self::ClientSuppliedIssuedTransport => {
                CallSetupFailureReason::UnsupportedTransport
            }
            Self::InvalidWaddleTransport(_) => CallSetupFailureReason::BadRequest,
            Self::SfuFailed => CallSetupFailureReason::TokenMintFailed,
            Self::CallsDenied(denial) => calls_denial_failure_reason(*denial),
        }
    }

    /// Convert the rewrite error into the appropriate outbound
    /// stanza shape. `UnsupportedTransport` follows the XEP-0166
    /// §10.2 "Recovering from a Negotiation Failure" pattern:
    /// empty IQ-result ack + a SEPARATE server-initiated
    /// `<iq type='set'><jingle action='session-terminate'>
    /// <reason><unsupported-transports/></reason></jingle></iq>`
    /// — the Jingle-specific reason condition for an unacceptable
    /// transport method. The other variants stay as stanza errors
    /// because they represent protocol-level errors (XEP-0166
    /// §10.4 / RFC 6120 stanza errors) rather than Jingle
    /// negotiation failures with a defined `<reason/>` condition.
    pub(in crate::protocol::handlers::jingle) fn into_error_reply(
        self,
        iq: &Iq,
        sid: &SessionId,
        from: &Jid,
    ) -> Vec<OutboundEvent> {
        match self {
            Self::UnsupportedTransport => unsupported_transports_termination(iq, sid, from),
            // Don't reflect the inner error string to the client —
            // it can leak parser internals or signing details. Log
            // it server-side and return a generic message.
            Self::InvalidWaddleTransport(inner) => {
                tracing::warn!(error = %inner, "rejecting Jingle stanza with invalid Waddle transport");
                error_reply(
                    iq,
                    DefinedCondition::BadRequest,
                    "invalid Waddle LiveKit transport",
                )
            }
            Self::ClientSuppliedIssuedTransport => error_reply(
                iq,
                DefinedCondition::BadRequest,
                "Waddle LiveKit transport credentials must be server-issued",
            ),
            Self::SfuFailed => {
                error_reply(iq, DefinedCondition::InternalServerError, "internal error")
            }
            Self::CallsDenied(denial) => calls_denial_reply(iq, denial),
        }
    }
}

/// The closed call-setup failure bucket of a tenant calls refusal.
pub(in crate::protocol::handlers::jingle) fn calls_denial_failure_reason(
    denial: CallsDenial,
) -> CallSetupFailureReason {
    match denial {
        CallsDenial::Disabled => CallSetupFailureReason::CallsDisabled,
        CallsDenial::ForeignRoom => CallSetupFailureReason::NotAuthorized,
        CallsDenial::RoomLimit { .. } | CallsDenial::ParticipantLimit { .. } => {
            CallSetupFailureReason::CallsQuotaExceeded
        }
    }
}

/// The stanza error of a tenant calls refusal. Calls switched off is
/// `service-unavailable` (RFC 6120 §8.3.3.19: the service is not provided);
/// a room of another tenant is `forbidden`; a limit reached is
/// `resource-constraint` of type `wait`, since a room or seat may free up.
pub(in crate::protocol::handlers::jingle) fn calls_denial_reply(
    iq: &Iq,
    denial: CallsDenial,
) -> Vec<OutboundEvent> {
    let (error_type, condition) = match denial {
        CallsDenial::Disabled => (ErrorType::Cancel, DefinedCondition::ServiceUnavailable),
        CallsDenial::ForeignRoom => (ErrorType::Auth, DefinedCondition::Forbidden),
        CallsDenial::RoomLimit { .. } | CallsDenial::ParticipantLimit { .. } => {
            (ErrorType::Wait, DefinedCondition::ResourceConstraint)
        }
    };
    let text = match denial {
        CallsDenial::Disabled => "calls are not available on this server",
        CallsDenial::ForeignRoom => "the call room does not belong to this server",
        CallsDenial::RoomLimit { .. } => "the server has no capacity for another call room",
        CallsDenial::ParticipantLimit { .. } => "the call room is full",
    };
    let err = Iq::Error {
        from: iq.to().cloned(),
        to: iq.from().cloned(),
        id: iq.id().to_string(),
        error: StanzaError::new(error_type, condition, "en", text),
        payload: None,
    };
    vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
        err,
    ))))]
}

/// XEP-0166 §10.2 conformant rejection of a session-initiate with
/// an unsupported transport. Emits two stanzas:
///
/// 1. Empty `<iq type='result'/>` ack of the session-initiate (the
///    XEP-0166 §6.3 IQ ack — required because the responder must
///    acknowledge the stanza before any Jingle-level negotiation
///    failure is communicated).
/// 2. Server-initiated `<iq type='set'>` carrying
///    `<jingle action='session-terminate'><reason>
///    <unsupported-transports/></reason></jingle>`. This is the
///    Jingle-specific reason condition for "the transport method
///    is unacceptable" per XEP-0166 §7.4.
///
/// `from` is the JID the server presents as the source of the
/// session-terminate. For 1:1 P2P sessions this is the
/// authenticated full JID (the peer the requester tried to call);
/// for Muji sessions this is the mixer JID.
pub(in crate::protocol::handlers::jingle) fn unsupported_transports_termination(
    iq: &Iq,
    sid: &SessionId,
    from: &Jid,
) -> Vec<OutboundEvent> {
    let ack = Iq::Result {
        from: iq.to().cloned(),
        to: iq.from().cloned(),
        id: iq.id().to_string(),
        payload: None,
    };
    let terminate = crate::xep::xep0166::session_terminate(
        sid.clone(),
        xmpp_parsers::jingle::Reason::UnsupportedTransports,
    );
    let terminate_iq = Iq::Set {
        from: Some(from.clone()),
        to: iq.from().cloned(),
        id: format!("jingle-terminate-{}", uuid::Uuid::new_v4()),
        payload: terminate.into(),
    };
    vec![
        OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(ack)))),
        OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(terminate_iq)))),
    ]
}

/// Validate that `content` carries the empty Waddle LiveKit transport
/// placeholder (`urn:waddle:transports:livekit:0` in its `Request`
/// form). Client-supplied issued credentials and foreign transports
/// are rejected without minting anything.
pub(in crate::protocol::handlers::jingle) fn validate_transport_placeholder(
    content: &Content,
) -> Result<(), RewriteError> {
    let Some(Transport::Unknown(transport_elem)) = &content.transport else {
        return Err(RewriteError::UnsupportedTransport);
    };
    if transport_elem.ns() != NS_WADDLE_LIVEKIT_TRANSPORT {
        return Err(RewriteError::UnsupportedTransport);
    }
    let parsed = WaddleLiveKitTransport::try_from(transport_elem)
        .map_err(RewriteError::InvalidWaddleTransport)?;
    match parsed {
        WaddleLiveKitTransport::Issued(_) => Err(RewriteError::ClientSuppliedIssuedTransport),
        WaddleLiveKitTransport::Request => Ok(()),
    }
}

/// Rewrite every `<content/>`'s transport placeholder with ONE
/// freshly-issued LiveKit join token shared across all contents.
///
/// #1142: LiveKit's identity model is "one identity per participant";
/// the audio/video split lives below the LiveKit layer, so all
/// contents of a negotiation stanza must share the same credential.
/// Minting per content burned one JTI per `<content/>` — a few
/// two-content renegotiations pushed still-live JTIs out of the
/// 16-slot per-participant FIFO, leaving them unrevocable on hangup.
///
/// Every placeholder is validated *before* the single mint so a
/// malformed later content cannot leave an orphaned JTI in the
/// tracker.
pub(in crate::protocol::handlers::jingle) fn rewrite_contents_transport(
    contents: &mut [Content],
    call_id: &CallId,
    correlation: &CallCorrelationId,
    peer_identity: &Identity,
    capabilities: MediaCapabilities,
    sfu: &dyn SfuService,
    admission: Admission<'_>,
) -> Result<(), RewriteError> {
    for content in contents.iter() {
        validate_transport_placeholder(content)?;
    }
    if contents.is_empty() {
        return Ok(());
    }
    let grant = admission
        .grant(sfu, call_id, peer_identity)
        .map_err(|denial| {
            record_sfu_token_denial(call_id, peer_identity, denial);
            RewriteError::CallsDenied(denial)
        })?;
    let token = match sfu.issue_join_token(&grant, capabilities) {
        Ok(token) => {
            record_sfu_token_minted(call_id, correlation, peer_identity, capabilities);
            token
        }
        Err(error) => {
            record_sfu_token_mint_failure(call_id, correlation, peer_identity, &error);
            return Err(RewriteError::SfuFailed);
        }
    };
    apply_issued_transport(contents, token);
    Ok(())
}

pub(in crate::protocol::handlers::jingle) fn apply_issued_transport(
    contents: &mut [Content],
    token: waddle_sfu::JoinToken,
) {
    let issued = WaddleLiveKitTransport::Issued(IssuedTransport {
        url: token.url,
        room: token.room,
        identity: token.identity,
        token: token.jwt,
    });
    let issued_elem = issued.to_element();
    for content in contents.iter_mut() {
        content.transport = Some(Transport::Unknown(issued_elem.clone()));
    }
}

/// How a mint obtains its grant: by checking a tenant's policy now, or from
/// the check that already ran before durable admission.
pub(in crate::protocol::handlers::jingle) enum Admission<'a> {
    Check {
        tenant_domain: &'a str,
        muc_domain: Option<&'a str>,
        policy: &'a TenantCallsPolicy,
    },
    Granted(MintGrant),
}

impl<'a> Admission<'a> {
    /// Check the policy of the tenant serving `ctx`.
    fn check(ctx: &StanzaContext<'a>) -> Self {
        Self::Check {
            tenant_domain: ctx.domain,
            muc_domain: ctx.muc_domain,
            policy: ctx.calls,
        }
    }

    /// The grant for `identity` in `call_id`. A grant made for another call
    /// or identity is refused as a foreign room.
    fn grant(
        self,
        sfu: &dyn SfuService,
        call_id: &CallId,
        identity: &Identity,
    ) -> Result<MintGrant, CallsDenial> {
        match self {
            Self::Check {
                tenant_domain,
                muc_domain,
                policy,
            } => policy.authorize(sfu, tenant_domain, muc_domain, call_id, identity),
            Self::Granted(grant) if grant.call_id() == call_id && grant.identity() == identity => {
                Ok(grant)
            }
            Self::Granted(_) => Err(CallsDenial::ForeignRoom),
        }
    }
}

fn record_sfu_token_denial(call_id: &CallId, identity: &Identity, denial: CallsDenial) {
    tracing::warn!(
        room = %call_id.as_str(),
        user = %identity.as_jid().to_bare(),
        reason = %denial,
        "LiveKit SFU token refused by tenant calls policy"
    );
}

pub(in crate::protocol::handlers::jingle) fn record_sfu_token_minted(
    call_id: &CallId,
    correlation: &CallCorrelationId,
    identity: &Identity,
    capabilities: MediaCapabilities,
) {
    let user = identity.as_jid().to_bare();
    let media_access = capabilities.media_access();
    tracing::info!(
        room = %call_id.as_str(),
        call.id = %correlation,
        user = %user,
        media_access = media_access.as_str(),
        "LiveKit SFU token minted"
    );
    crate::telemetry::call::increment_sfu_token_minted(media_access);
}

pub(in crate::protocol::handlers::jingle) fn record_sfu_token_mint_failure(
    call_id: &CallId,
    correlation: &CallCorrelationId,
    identity: &Identity,
    error: &SfuError,
) {
    let user = identity.as_jid().to_bare();
    let reason = SfuDenialReason::InternalError;
    tracing::warn!(
        room = %call_id.as_str(),
        call.id = %correlation,
        user = %user,
        reason = reason.value(),
        error = %error,
        "LiveKit SFU token mint failed"
    );
    crate::telemetry::call::increment_sfu_token_denied(reason);
}

pub(in crate::protocol::handlers::jingle) fn record_sfu_token_authorization_denial(
    room: &BareJid,
    user: &BareJid,
) {
    let reason = SfuDenialReason::NotAuthorized;
    tracing::warn!(
        room = %room,
        user = %user,
        reason = reason.value(),
        "SFU token request denied"
    );
    crate::telemetry::call::increment_sfu_token_denied(reason);
}

pub(in crate::protocol::handlers::jingle) fn revoke_other_dm_participants(
    sfu: &dyn SfuService,
    call_id: &CallId,
    initiator: &Identity,
    responder: &Identity,
) {
    for participant in sfu.participants_for_call(call_id) {
        if &participant != initiator && &participant != responder {
            let _ = sfu.unregister_call_participant(call_id, &participant, None);
        }
    }
}

pub(in crate::protocol::handlers::jingle) fn prune_expired_pending_dm_invites(
    pending: &mut HashMap<CallId, PendingDmInvite>,
) {
    let now = Instant::now();
    pending.retain(|_, invite| !invite.is_expired(now));
}

pub(in crate::protocol::handlers::jingle) fn iq_set_jingle(iq: &Iq) -> Option<&Element> {
    match iq {
        Iq::Set { payload, .. } if payload.name() == "jingle" && payload.ns() == NS_JINGLE => {
            Some(payload)
        }
        _ => None,
    }
}

/// Empty `<iq type='result'/>` acknowledging a `session-terminate`
/// per XEP-0166 §6.7, emitted server-side when the addressed peer's
/// registration is already gone (survivor terminate, #1131) and there
/// is nobody left to forward the terminate to. `from` mirrors the
/// stanza's `to` so the ack appears from the party the terminate was
/// addressed to, matching the §6.7 example shape.
pub(in crate::protocol::handlers::jingle) fn terminate_ack(original: &Iq) -> Vec<OutboundEvent> {
    let ack = Iq::Result {
        from: original.to().cloned(),
        to: original.from().cloned(),
        id: original.id().to_string(),
        payload: None,
    };
    vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
        ack,
    ))))]
}

/// Forward a Jingle request to `peer` unchanged, with `sender`, the
/// authenticated session, as its `from`: the peer's client answers it.
pub fn forward_to_peer(iq: &Iq, peer: Jid, sender: &jid::FullJid) -> Vec<OutboundEvent> {
    let (header, payload) = iq.clone().split();
    let forwarded = xmpp_parsers::iq::Iq::assemble(
        xmpp_parsers::iq::IqHeader {
            from: Some(sender.clone().into()),
            to: Some(peer.clone()),
            id: header.id,
        },
        payload,
    );
    vec![OutboundEvent::RouteToConnection {
        jid: peer,
        stanza: Box::new(Stanza::Iq(Box::new(forwarded))),
        call_setup: None,
    }]
}

/// `<item-not-found/>` + `<unknown-session xmlns='urn:xmpp:jingle:errors:1'/>`
/// per the XEP-0166 error table: the stanza references a `sid` with no
/// live session (duplicate terminate, terminate glare, long-dead
/// session). Deliberately NOT `<forbidden/>` (#1131) — nothing was
/// torn down and repeating the request changes nothing.
pub fn unknown_session_error() -> StanzaError {
    let mut error = StanzaError::new(
        ErrorType::Cancel,
        DefinedCondition::ItemNotFound,
        "en",
        "unknown Jingle session",
    );
    error.other = Some(crate::xep::xep0166::unknown_session_condition());
    error
}

/// [`unknown_session_error`] in answer to `original`.
pub fn unknown_session_reply(original: &Iq) -> Vec<OutboundEvent> {
    let err = Iq::Error {
        from: original.to().cloned(),
        to: original.from().cloned(),
        id: original.id().to_string(),
        error: unknown_session_error(),
        payload: None,
    };
    vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
        err,
    ))))]
}

pub(in crate::protocol::handlers::jingle) fn error_reply(
    original: &Iq,
    cond: DefinedCondition,
    text: &str,
) -> Vec<OutboundEvent> {
    let err = Iq::Error {
        from: original.to().cloned(),
        to: original.from().cloned(),
        id: original.id().to_string(),
        error: StanzaError::new(ErrorType::Cancel, cond, "en", text),
        payload: None,
    };
    vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
        err,
    ))))]
}
