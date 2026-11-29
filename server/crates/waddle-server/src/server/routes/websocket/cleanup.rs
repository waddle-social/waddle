use super::frame::ResponseBatch;
use super::registration::{retire_binding, retire_remote_binding, withdraw_binding};
use super::replay::{
    drain_outbound_into_replay, drain_outbound_into_terminal_recovery, PendingRowDrainPolicy,
    ReplayDrainSink, TerminalDrainContext,
};
use super::state::MembershipGenerationFilter;
use super::state::WsConnState;
use super::stream_management::sm_show_from_name;
use super::LocalDepartureItem;
use super::{
    debug, handlers, info, mpsc, warn, ActorRef, Arc, BareJid, ConnectionPhase, FullJid,
    InFlightLease, LeaveByRealJid, OutboundStanza, PendingLocalMucDepartures, RoomActor,
    RoomConfig, Stanza, WebSocketState,
};
#[cfg(feature = "clustering")]
use crate::clustering::ordered_relay::MucProxyOrigin;
#[cfg(feature = "clustering")]
use crate::clustering::ordered_relay::OrderedRelayMucProxyKind;
#[cfg(feature = "clustering")]
use crate::clustering::route_bridge::MucProxyRouteDecision;
#[cfg(feature = "clustering")]
use crate::clustering::ClusteringHandles;
use crate::pending_delivery::FlushOutcome;
use crate::pending_delivery::MamArchiveResolver;
use crate::server::routes::interpret::OrderedRelayRouteOrigin;
#[cfg(feature = "clustering")]
use crate::server::routes::interpret::OrderedRelayRouteOriginKind;
#[cfg(feature = "clustering")]
use crate::server::routes::websocket::state::RemoteMucMembershipSnapshot;
use crate::sm_promotion::DisplacedPromotionDeps;
use crate::sm_promotion::PromotionSessionGuard;
use crate::sm_promotion::RowBackedReleaseOutcome;
use crate::sm_promotion::TerminalOverflowPromotionDeps;
use std::collections::HashSet;
use waddle_xmpp::muc::durable::OccupancyLeaveCause;
use waddle_xmpp::muc::room_actor::{
    LeaveDisposition, LeaveOutcome, LeaveSessionSelector, SealGuard,
};
use waddle_xmpp::muc::room_registry_actor::{RoomAcquisition, RoomRegistryError};
use waddle_xmpp::muc::{MucRemovalCause, RoomRegistry};
use waddle_xmpp::stream_management::SmSessionRegistry as _;
use waddle_xmpp::xep::xep0272::Muji;
use waddle_xmpp::xep::xep0421::OccupantIdentity;

mod durable_sm;
pub(crate) use durable_sm::{replace_durable_resource_sessions, run_durable_sm_sweep};

/// A force-detach may race a short, in-flight operation on the old
/// `UserActor`.  Keep the resume handoff on its synchronous path for those
/// brief windows rather than immediately handing it to the janitor.
const FORCE_DETACH_BUSY_UNREGISTER_ATTEMPTS: usize = 3;

#[cfg(test)]
tokio::task_local! {
    pub(super) static POST_DETACH_STORE_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(all(test, feature = "clustering"))]
tokio::task_local! {
    static REMOTE_MUC_CLEANUP_TAKEN_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

fn force_detach_busy_unregister_backoff(attempt: usize) -> std::time::Duration {
    std::time::Duration::from_millis(50 * (attempt as u64 + 1))
}

pub(super) async fn retry_force_detach_busy_unregister<F, Fut, E>(
    mut unregister: F,
) -> Result<waddle_xmpp::registry::UnregisterAndReleaseOutcome, E>
where
    F: FnMut() -> Fut,
    Fut:
        std::future::Future<Output = Result<waddle_xmpp::registry::UnregisterAndReleaseOutcome, E>>,
{
    for attempt in 0..FORCE_DETACH_BUSY_UNREGISTER_ATTEMPTS {
        let outcome = unregister().await;
        if matches!(
            &outcome,
            Ok(
                waddle_xmpp::registry::UnregisterAndReleaseOutcome::RetryableFailure(
                    waddle_xmpp::registry::user_registry::UnregisterAndReleaseRetryableFailure::UserActorBusy
                )
            )
        ) && attempt + 1 < FORCE_DETACH_BUSY_UNREGISTER_ATTEMPTS
        {
            tokio::time::sleep(force_detach_busy_unregister_backoff(attempt)).await;
            continue;
        }
        return outcome;
    }
    unreachable!("force-detach busy retry loop always returns")
}

fn muji_reflection_rank(muji: &Muji) -> u8 {
    if muji.is_empty() {
        0
    } else if muji.is_active() {
        2
    } else {
        1
    }
}

/// Broadcast a `<presence type='unavailable'/>` from the leaving
/// occupant's room-nick JID to every remaining occupant when their
/// LAST session for that nick departs.
///
/// XEP-0045 §7.14: the room is responsible for telling remaining
/// occupants that an occupant has left. The wire shape (room/nick
/// `from`, hat-less, `<x xmlns='muc#user'>` with role/affiliation,
/// XEP-0421 `<occupant-id/>`) is produced by the typed
/// `waddle_xmpp::muc::build_leave_presence` builder.
///
/// Used by both the explicit-leave path (`handle_muc_leave`) and the
/// unclean-disconnect path (`cleanup_muc_presence`) so the two cannot
/// drift. Prior to this helper, `cleanup_muc_presence` skipped the
/// broadcast entirely, which manifested as the "N in call" chip
/// staying lit forever after a tab close: other occupants never
/// received the leave signal, so their client-side
/// `$mucCallParticipants` never cleared the stale nick.
/// Why a bounded `LeaveByRealJid` ask produced no disposition.
#[derive(Debug)]
pub(crate) enum LeaveAskFailure {
    /// The whole ask (mailbox admission + reply) exceeded `LEAVE_ASK_TIMEOUT`.
    /// The actor may or may not have completed the departure: the retry
    /// carries the same attempt id so a completed one replays its receipt.
    Timeout,
    /// The actor answered with a typed error (sealed / ownership).
    Handler(waddle_xmpp::muc::room_actor::RoomActorError),
    /// The actor is not running or stopped before replying.
    Transport,
}

/// One bounded `LeaveByRealJid` ask: mailbox admission and the reply share a
/// single `LEAVE_ASK_TIMEOUT` deadline, so a wedged room costs a caller at
/// most that once.
pub(crate) async fn ask_leave_bounded(
    actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    message: LeaveByRealJid,
) -> Result<LeaveDisposition, LeaveAskFailure> {
    match tokio::time::timeout(
        super::LEAVE_ASK_TIMEOUT,
        actor.ask(message).mailbox_timeout(super::LEAVE_ASK_TIMEOUT),
    )
    .await
    {
        Err(_elapsed) => Err(LeaveAskFailure::Timeout),
        Ok(Ok(disposition)) => Ok(disposition),
        Ok(Err(kameo::error::SendError::Timeout(_))) => Err(LeaveAskFailure::Timeout),
        Ok(Err(kameo::error::SendError::HandlerError(error))) => {
            Err(LeaveAskFailure::Handler(error))
        }
        Ok(Err(_)) => Err(LeaveAskFailure::Transport),
    }
}

/// Queue an acknowledgement for a delivered `LeaveByRealJid` reply so the
/// actor drops the departure receipt it retained for lost-reply replay.
///
/// Awaiting mailbox admission is deliberate: dropping a full-mailbox
/// `try_send` would leave a normal-path receipt replayable. The wait is
/// bounded by one leave deadline (a wedged room must not stall the caller),
/// and an acknowledgement that could not be handed over in time becomes a
/// retained [`LocalDepartureItem::AckReceipt`] the janitor retries: the
/// effects already ran, so the receipt MUST go, or a later gone-JID leave of
/// the same cause would replay them.
pub(crate) async fn ack_departure_receipt(
    pending: &PendingLocalMucDepartures,
    actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room: &BareJid,
    jid: &FullJid,
    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId,
) {
    if try_ack_departure_receipt(actor, attempt).await {
        return;
    }
    pending.record(LocalDepartureItem::AckReceipt {
        room: room.clone(),
        jid: jid.clone(),
        attempt,
        absent_sweeps: 0,
    });
}

/// A live task's effects ran: hand its write-ahead entry over to the owed
/// acknowledgement (atomically, before awaiting the actor), then deliver the
/// acknowledgement; the owed entry is cleared only on an authoritative answer.
pub(crate) fn acknowledge_in_flight(
    pending: &Arc<PendingLocalMucDepartures>,
    actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    in_flight: &LocalDepartureItem,
    acknowledge: waddle_xmpp::muc::room_actor::LeaveAttemptId,
) {
    let LocalDepartureItem::InFlight { room, jid, .. } = in_flight else {
        return;
    };
    // Synchronous handover first: from here the only responsibility is the
    // acknowledgement, which is delivered by a detached task so the caller
    // (a WS handler under the frame backstop, a cleanup task) returns its own
    // response/effects immediately and cannot be cancelled mid-ack.
    pending.convert_in_flight_to_ack(in_flight, acknowledge);
    let pending = Arc::clone(pending);
    let actor = actor.clone();
    let (room, jid) = (room.clone(), jid.clone());
    tokio::spawn(async move {
        if try_ack_departure_receipt(&actor, acknowledge).await {
            pending.complete_ack(&room, &jid, acknowledge);
        }
    });
}

/// One bounded attempt to deliver the acknowledgement; `true` only once the
/// authoritative actor answered that the receipt is dropped. A timeout, a
/// dead actor, or an actor that lost ownership (its ledger may be on its way
/// to a successor) all leave the acknowledgement owed.
pub(crate) async fn try_ack_departure_receipt(
    actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId,
) -> bool {
    matches!(
        tokio::time::timeout(
            super::LEAVE_ASK_TIMEOUT,
            actor
                .ask(waddle_xmpp::muc::room_actor::AckDepartureReceipt { attempt })
                .mailbox_timeout(super::LEAVE_ASK_TIMEOUT)
                .reply_timeout(super::LEAVE_ASK_TIMEOUT),
        )
        .await,
        Ok(Ok(
            waddle_xmpp::muc::room_actor::AckDepartureOutcome::Acknowledged
        ))
    )
}

/// Deliver the XEP-0045 §7.14 self-presence (`<status code='110'/>`) of a
/// completed departure to the leaver's own session, for departures whose
/// reply was lost and that the janitor replayed later.
pub(crate) async fn echo_muc_self_unavailable(
    state: &WebSocketState,
    room_jid: &BareJid,
    sender_jid: &FullJid,
    leaving_room_jid: &FullJid,
    affiliation: waddle_xmpp_core::Affiliation,
    removal: MucRemovalCause,
) {
    // An occupancy nobody was told of is not told of as ended either.
    if !removal.is_announced() {
        return;
    }
    let from_jid = leaving_room_jid.clone();
    let sender_bare = sender_jid.to_bare();
    let identity = OccupantIdentity {
        bare_jid: &sender_bare,
        real_jid: Some(sender_jid),
        secret: &state.deps.occupant_id_secret,
        hats: &state.deps.app_state.server_hats,
    };
    let presence = waddle_xmpp::muc::build_leave_presence(
        &from_jid,
        sender_jid,
        affiliation,
        waddle_xmpp::muc::MucPresenceStatus::new(true, false).removed_by(removal),
        &identity,
    );
    super::handlers::presence::route_room_presence_to_occupant(
        state,
        room_jid,
        sender_jid,
        Stanza::Presence(presence),
    )
    .await;
}

/// Per-recipient progress of a departure's fan-out, recorded on the
/// retained inventory entry so a task that dies mid fan-out is resumed from
/// the first recipient it did NOT reach (never announcing the departure twice
/// to the ones it did).
pub(crate) struct LeaveFanOutProgress<'a> {
    /// Recipients already notified by an earlier (died) attempt at this
    /// departure: skipped.
    pub skip: &'a HashSet<FullJid>,
    /// Where to record progress — the live task's own inventory entry. `None`
    /// for the janitor, whose item is drained from the inventory while it
    /// runs (its own fan-out is not resumable; it only consumes `skip`).
    pub record: Option<(&'a PendingLocalMucDepartures, &'a LocalDepartureItem)>,
}

impl LeaveFanOutProgress<'_> {
    fn already_notified(&self, recipient: &FullJid) -> bool {
        self.skip.contains(recipient)
    }

    fn notified(&self, recipient: &FullJid) {
        if let Some((pending, item)) = self.record {
            pending.note_notified(item, recipient);
        }
    }
}

pub(crate) static NO_SKIP: std::sync::LazyLock<HashSet<FullJid>> =
    std::sync::LazyLock::new(HashSet::new);

/// Outcome of one resumable departure fan-out pass.
#[must_use]
pub(crate) struct LeaveFanOutResult {
    /// `true` when every unskipped recipient finished within the fan-out
    /// timeout; `false` when the pass timed out with unfinished recipients.
    pub(crate) completed: bool,
    /// Recipients whose presence batch completed during this pass (never
    /// includes recipients cut short by a timeout).
    pub(crate) newly_notified: Vec<FullJid>,
}

impl LeaveFanOutResult {
    pub(crate) const fn completed() -> Self {
        Self {
            completed: true,
            newly_notified: Vec::new(),
        }
    }
}

pub(crate) async fn broadcast_muc_leave_to_remaining_resumable(
    state: &WebSocketState,
    room_jid: &BareJid,
    sender_jid: &FullJid,
    outcome: &LeaveOutcome,
    removal: MucRemovalCause,
    progress: Option<LeaveFanOutProgress<'_>>,
) -> LeaveFanOutResult {
    // Those who stay never saw an unannounced occupancy begin.
    if !outcome.removed_last_session || !removal.is_announced() {
        return LeaveFanOutResult::completed();
    }
    let from_jid = outcome.leaving_room_jid.clone();
    let sender_bare = sender_jid.to_bare();
    let mut batches: Vec<(FullJid, Vec<Stanza>)> =
        Vec::with_capacity(outcome.remaining_occupants.len());
    for occupant_jid in &outcome.remaining_occupants {
        if progress
            .as_ref()
            .is_some_and(|progress| progress.already_notified(occupant_jid))
        {
            continue;
        }
        let identity = OccupantIdentity {
            bare_jid: &sender_bare,
            real_jid: Some(sender_jid),
            secret: &state.deps.occupant_id_secret,
            hats: &state.deps.app_state.server_hats,
        };
        let presence = waddle_xmpp::muc::build_leave_presence(
            &from_jid,
            occupant_jid,
            outcome.affiliation,
            waddle_xmpp::muc::MucPresenceStatus::new(false, false).removed_by(removal),
            &identity,
        );
        batches.push((occupant_jid.clone(), vec![Stanza::Presence(presence)]));
    }
    let mut newly_notified = Vec::with_capacity(batches.len());
    let completed = super::handlers::presence::fan_out_room_presences(
        state,
        room_jid,
        batches,
        |occupant_jid| {
            if let Some(progress) = progress.as_ref() {
                progress.notified(occupant_jid);
            }
            newly_notified.push(occupant_jid.clone());
        },
    )
    .await;
    LeaveFanOutResult {
        completed,
        newly_notified,
    }
}

/// The leave fan-out (last session) and the Muji-clear fan-out (siblings
/// remain) are mutually exclusive for one departure, so one progress list
/// serves whichever runs.
pub(crate) async fn broadcast_muc_muji_clear_to_remaining_resumable(
    state: &WebSocketState,
    room_jid: &BareJid,
    leaving_real_jid: &FullJid,
    outcome: &LeaveOutcome,
    progress: Option<LeaveFanOutProgress<'_>>,
) -> LeaveFanOutResult {
    if outcome.removed_last_session || !outcome.cleared_muji_state {
        return LeaveFanOutResult::completed();
    }
    let from_jid = outcome.leaving_room_jid.clone();
    let mut entries = Vec::with_capacity(outcome.remaining_muji_sessions.len() + 1);
    entries.push((leaving_real_jid.clone(), Muji::default()));
    entries.extend(outcome.remaining_muji_sessions.iter().cloned());
    entries.sort_by_key(|(owner_jid, muji)| (muji_reflection_rank(muji), owner_jid.to_string()));
    let mut batches: Vec<(FullJid, Vec<Stanza>)> =
        Vec::with_capacity(outcome.remaining_occupants.len());
    for occupant_jid in &outcome.remaining_occupants {
        if progress
            .as_ref()
            .is_some_and(|progress| progress.already_notified(occupant_jid))
        {
            continue;
        }
        let mut stanzas = Vec::with_capacity(entries.len());
        for (owner_jid, muji) in &entries {
            let owner_bare = owner_jid.to_bare();
            let identity = OccupantIdentity {
                bare_jid: &owner_bare,
                real_jid: Some(owner_jid),
                secret: &state.deps.occupant_id_secret,
                hats: &state.deps.app_state.server_hats,
            };
            let is_self = occupant_jid.to_bare() == owner_bare;
            let mut presence = waddle_xmpp::muc::build_occupant_presence(
                &from_jid,
                occupant_jid,
                outcome.affiliation,
                outcome.role,
                waddle_xmpp::muc::MucPresenceStatus::new(is_self, false),
                &identity,
            );
            if !muji.is_empty() {
                presence.payloads.push(muji.to_element());
            }
            stanzas.push(Stanza::Presence(presence));
        }
        batches.push((occupant_jid.clone(), stanzas));
    }
    let mut newly_notified = Vec::with_capacity(batches.len());
    let completed = super::handlers::presence::fan_out_room_presences(
        state,
        room_jid,
        batches,
        |occupant_jid| {
            if let Some(progress) = progress.as_ref() {
                progress.notified(occupant_jid);
            }
            newly_notified.push(occupant_jid.clone());
        },
    )
    .await;
    LeaveFanOutResult {
        completed,
        newly_notified,
    }
}

/// Whether a MUC-presence cleanup pass completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MucCleanupOutcome {
    Completed,
    Failed,
}

/// Clean up the MUC room presence of `jid` in every local room.
#[cfg(test)]
pub async fn cleanup_muc_presence_for_jid(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
) -> MucCleanupOutcome {
    if cleanup_muc_presence(state, jid, session, MucRemovalCause::Voluntary).await {
        MucCleanupOutcome::Completed
    } else {
        MucCleanupOutcome::Failed
    }
}

/// Hand the local-departure janitor responsibility for unseating an occupancy
/// maintenance proved abandoned (#1803), BEFORE any inline sweep runs.
///
/// Synchronous on purpose: the ghost repair settles a whole chunk of copies and
/// then sweeps the ghosts one by one under a bounded budget, and a cancellation
/// between two sweeps must not leave an already-settled ghost with nobody owing
/// its removal. The inline sweep that follows is an optimization; when it has
/// already unseated the occupancy the janitor's redrive is a generation-scoped
/// leave that answers `NotOccupant` and completes.
pub(crate) fn retain_abandoned_muc_occupancy_sweep(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    removal: MucRemovalCause,
) {
    let remote_ceiling = state
        .deps
        .protocol
        .remote_muc_memberships
        .generation_watermark();
    state
        .deps
        .protocol
        .pending_local_muc_departures
        .record(LocalDepartureItem::FullJidSweep {
            jid: jid.clone(),
            selector: session,
            attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
            remote_ceiling,
            removal,
        });
}

/// A fresh full-JID leave sweep for an occupancy maintenance proved abandoned
/// (#1803). Unlike [`redrive_local_muc_cleanup`] it is not replaying a sweep the
/// janitor already holds, so a room enumeration or lookup failure records a
/// `FullJidSweep` and the local-departure janitor retries the eviction.
pub(crate) async fn sweep_abandoned_muc_occupancy(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    removal: MucRemovalCause,
) -> MucCleanupOutcome {
    if cleanup_muc_presence(state, jid, session, removal).await {
        MucCleanupOutcome::Completed
    } else {
        MucCleanupOutcome::Failed
    }
}

/// Unseat `jid` from `room` alone, for an occupancy the service found it
/// can no longer reach there, such as the seat of an occupant at another
/// server whose stream failed. Only that room's actor is asked, so the cost
/// does not grow with the rooms this process holds; a failure records a
/// sweep the local-departure janitor retries, pinned to the same session.
pub(crate) async fn sweep_abandoned_room_occupancy(
    state: &WebSocketState,
    room: &BareJid,
    jid: &FullJid,
    session: LeaveSessionSelector,
    removal: MucRemovalCause,
) -> MucCleanupOutcome {
    let swept = cleanup_muc_presence_in(
        state,
        jid,
        session,
        None,
        LocalSweep {
            remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
            attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
            recording: SweepFailureRecording::RecordSweep,
            scope: LocalRoomSweepScope::EveryRoom,
            removal,
        },
        Some(room),
    )
    .await;
    if swept {
        MucCleanupOutcome::Completed
    } else {
        MucCleanupOutcome::Failed
    }
}

/// Re-drive the local room traversal after a retained departure becomes due.
pub(crate) async fn redrive_local_muc_cleanup(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId,
    remote_ceiling: u64,
    removal: MucRemovalCause,
) -> MucCleanupOutcome {
    // The redrive re-uses the ORIGINAL sweep's attempt as its occupancy-order
    // ceiling: sessions that (re)joined since are classified `Superseded` by
    // the actor instead of being evicted by a late retry (#1647). Failures
    // do not re-record the sweep — the janitor requeues it with backoff.
    if cleanup_muc_presence_with_origin(
        state,
        jid,
        session,
        None,
        LocalSweep {
            remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
            attempt,
            recording: SweepFailureRecording::JanitorRequeues { remote_ceiling },
            scope: LocalRoomSweepScope::EveryRoom,
            removal,
        },
    )
    .await
    {
        MucCleanupOutcome::Completed
    } else {
        MucCleanupOutcome::Failed
    }
}

/// #1249: re-drive the MUC cleanup for a session that no longer exists
/// locally. Called by the reconciliation janitor for occupants whose
/// earlier disconnect cleanup could not reach the remote room owner
/// (node unreachable, claim lookup failure, origin claim held
/// elsewhere) — `cleanup_remote_muc_presence` re-takes the restored
/// membership snapshots and retries the relay, so occupancy converges
/// instead of ghosting until the next same-JID disconnect.
///
/// Runs the FULL cleanup (remote relay pass + local room sweep), not
/// just the remote pass: a room claim that migrated to THIS node
/// between the failed relay and the re-drive classifies as
/// `LocalRoom` / `NoRemoteOccupancy` (membership forgotten), and only
/// the local `LeaveByRealJid` loop can then remove the occupancy from
/// the now-local `RoomActor` (codex review P1 on PR #1277).
///
/// Residual (documented, #1195): when the user's `UserActor` claim is
/// held by another node (second device online there) AND the
/// disconnect-time remote-resource relay failed (e.g. partition), the
/// re-drive retains its membership and observes ownership with backoff.
/// After five failed attempts, it checks every 15 minutes; acquisition
/// resumes once the live foreign claim is released or becomes stale.
#[cfg(feature = "clustering")]
pub(crate) async fn redrive_remote_muc_cleanup(
    state: &WebSocketState,
    jid: &FullJid,
    generation: MembershipGenerationFilter,
) -> MucCleanupOutcome {
    let remote_ceiling = state
        .deps
        .protocol
        .remote_muc_memberships
        .generation_watermark();
    if cleanup_muc_presence_with_origin(
        state,
        jid,
        LeaveSessionSelector::Any,
        None,
        LocalSweep {
            remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
            attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
            // The remote-membership reconciler already re-drives from the
            // authoritative membership snapshots, so this retry must not widen
            // a failed pass into a local `FullJidSweep` with selector `Any`.
            recording: SweepFailureRecording::JanitorRequeues { remote_ceiling },
            scope: LocalRoomSweepScope::MembershipBacked { generation },
            removal: MucRemovalCause::Voluntary,
        },
    )
    .await
    {
        MucCleanupOutcome::Completed
    } else {
        MucCleanupOutcome::Failed
    }
}

/// Response-path variant of [`maybe_evict_empty_room`]: run the guarded
/// destroy on a detached task so a handler under the frame backstop returns
/// its §7.14 self-presence without waiting on the registry. The detached ask
/// keeps the registry handle's bounded mailbox/reply timeouts, so transient
/// registry saturation resolves by waiting rather than by dropping the
/// request. The destroy stays revision-guarded.
pub(crate) fn evict_empty_room_detached(
    state: &WebSocketState,
    room_jid: &BareJid,
    outcome: &LeaveOutcome,
) {
    if !(outcome.removed_last_session && outcome.occupant_count == 0 && !outcome.is_persistent) {
        return;
    }
    let registry = state.deps.protocol.room_registry.clone();
    let pending = Arc::clone(&state.deps.protocol.pending_local_muc_departures);
    let room_jid = room_jid.clone();
    let occupancy_revision = outcome.occupancy_revision;
    tokio::spawn(async move {
        match RoomRegistry::wrap(registry)
            .destroy_room_if_inactive(
                room_jid.clone(),
                occupancy_revision,
                SealGuard::EmptyNonPersistent,
            )
            .await
        {
            Ok(outcome) if outcome.is_definitive() => {}
            // Retained by the registry, or the ask failed: the destroy stays
            // owed — retain it for the janitor, which retries the bounded ask
            // until the registry answers definitively.
            outcome => {
                warn!(room = %room_jid, ?outcome, "Detached guarded destroy of empty room not definitive; retained for retry");
                pending.record(LocalDepartureItem::EvictEmptyRoom {
                    room: room_jid,
                    occupancy_revision,
                });
            }
        }
    });
}

/// If `outcome` represents the final occupant leaving a
/// non-persistent (instant-style) MUC room, dispatch `DestroyRoom`
/// to the room registry so the per-room `RoomActor` is reaped and
/// its entry is removed from `RoomRegistryActor.rooms`.
///
/// Persistent rooms (`RoomConfig.persistent == true`, the default
/// and the shape Waddle channels use) are intentionally left in
/// place: the in-memory actor holds the authoritative caches for
/// affiliations, pin list, and room subject, and a separate
/// re-hydration audit is required before they can be safely
/// evicted. Empty persistent rooms therefore continue to retain
/// their actor across this PR; the residual growth they cause is
/// the next state-inventory-driven follow-up.
///
/// Errors here are logged and returned to sweep callers. Interactive leave
/// paths intentionally ignore the status because the leave itself has already
/// succeeded on the wire; failing that response would be worse than letting
/// the registry janitor catch the room on its next dead-actor sweep.
pub(crate) async fn maybe_evict_empty_room(
    state: &WebSocketState,
    room_jid: &BareJid,
    outcome: &LeaveOutcome,
) -> bool {
    let outcome_revision = outcome.occupancy_revision;
    if !(outcome.removed_last_session && outcome.occupant_count == 0 && !outcome.is_persistent) {
        return true;
    }
    // #1108: revision-guarded destroy. The registry asks the room actor
    // to seal itself only if it is still empty at the occupancy revision
    // captured by this leave — a join admitted after the leave bumps the
    // revision and the destroy refuses instead of orphaning the fresh
    // occupant.
    // Bounded: a stalled guarded destroy must not keep the leave task (and
    // its write-ahead retention) open indefinitely; an empty room left behind
    // is reaped by the registry's inactivity sweep.
    let destroyed = match tokio::time::timeout(
        2 * super::LEAVE_ASK_TIMEOUT,
        RoomRegistry::wrap(state.deps.protocol.room_registry.clone()).destroy_room_if_inactive(
            room_jid.clone(),
            outcome.occupancy_revision,
            SealGuard::EmptyNonPersistent,
        ),
    )
    .await
    {
        Ok(Ok(outcome)) if outcome.is_definitive() => outcome.destroyed(),
        Ok(Ok(outcome)) => {
            // Retained by the registry: hand the owed destroy to the janitor.
            warn!(room = %room_jid, ?outcome, "Guarded destroy of empty room retained; requeued");
            state.deps.protocol.pending_local_muc_departures.record(
                LocalDepartureItem::EvictEmptyRoom {
                    room: room_jid.clone(),
                    occupancy_revision: outcome_revision,
                },
            );
            return true;
        }
        Ok(Err(error)) => {
            warn!(room = %room_jid, error = %error, "Failed guarded destroy of empty room; retained for retry");
            state.deps.protocol.pending_local_muc_departures.record(
                LocalDepartureItem::EvictEmptyRoom {
                    room: room_jid.clone(),
                    occupancy_revision: outcome_revision,
                },
            );
            return false;
        }
        Err(_) => {
            warn!(room = %room_jid, "Guarded destroy of empty room timed out; retained for retry");
            state.deps.protocol.pending_local_muc_departures.record(
                LocalDepartureItem::EvictEmptyRoom {
                    room: room_jid.clone(),
                    occupancy_revision: outcome_revision,
                },
            );
            return false;
        }
    };
    if destroyed {
        debug!(
            room = %room_jid,
            "Evicted empty non-persistent MUC room from registry"
        );
    } else {
        // Either the room was already absent (race with another leave path) or
        // a new occupant was admitted after this leave. Either way we don't
        // want to fail the user's leave on this.
        debug!(
            room = %room_jid,
            "Guarded eviction returned false; room re-admitted an occupant or was already cleared"
        );
    }
    true
}

/// Whether [`cleanup_connection_shutdown`] actually persisted a detached,
/// resumable XEP-0198 snapshot (council-adjudicated FIX 4: "ack only what
/// actually happened"). The cross-node resume force-detach ack
/// (`connection.rs`) maps [`Self::Detached`] onto
/// [`waddle_xmpp::registry::ForceDetachOutcome::Detached`] — the only
/// outcome that authorizes the remote asker's `steal_for_resume` — and
/// every other exit path (superseded, no cleanup-eligible JID, not
/// resumable, no registry ownership, non-owned entry, `store_session`
/// failure, ownership-moved-during-detach) onto
/// [`waddle_xmpp::registry::ForceDetachOutcome::NotPersisted`], which the
/// bridge/asker treat identically to "not live locally" (re-check
/// persistence, retry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "the cross-node resume force-detach ack must reflect whether a snapshot was actually persisted"]
pub(super) enum ConnectionShutdownOutcome {
    /// A detach-for-resume snapshot was persisted (`store_session`
    /// succeeded).
    Detached,
    /// No detach-for-resume snapshot was persisted by this call.
    NotPersisted,
}

pub(super) async fn cleanup_connection_shutdown(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    conn: &mut WsConnState,
    superseded: bool,
) -> ConnectionShutdownOutcome {
    let ending = EndingConnection::of(conn);
    #[cfg(feature = "clustering")]
    let occupant = EndingOccupant::of(conn);
    let teardown = Box::pin(cleanup_connection_shutdown_inner(
        state,
        outbound_rx,
        conn,
        superseded,
        None,
    ));
    #[cfg(feature = "clustering")]
    let teardown = ENDING_OCCUPANT.scope(occupant, teardown);
    let outcome = teardown.await;
    ending.finish(state, outcome).await;
    outcome
}

/// What a connection's end reports once its teardown has run: its binding
/// at the account coordinator.
struct EndingConnection {
    account_binding: Option<super::account_binding::AccountBindingLink>,
}

impl EndingConnection {
    fn of(conn: &mut WsConnState) -> Self {
        Self {
            account_binding: conn.account_binding.take(),
        }
    }

    async fn finish(self, state: &WebSocketState, outcome: ConnectionShutdownOutcome) {
        super::account_binding::finish_teardown(state, self.account_binding, outcome).await;
        #[cfg(feature = "test-support")]
        super::characterization_seams::observe_teardown_finished();
    }
}

/// The identity an ending connection leaves its remote rooms under.
#[cfg(feature = "clustering")]
#[derive(Clone)]
struct EndingOccupant {
    principal: waddle_xmpp::auth::AuthenticatedPrincipalRef,
    occupancy: waddle_xmpp_core::OccupancySessionGeneration,
}

#[cfg(feature = "clustering")]
impl EndingOccupant {
    fn of(conn: &WsConnState) -> Option<Self> {
        let principal = conn
            .authenticated_session
            .as_ref()?
            .authenticated_principal_ref()
            .ok()?;
        Some(Self {
            principal,
            occupancy: conn.occupancy_session,
        })
    }
}

#[cfg(feature = "clustering")]
tokio::task_local! {
    // Set for the teardown of one connection. The remote-room sweep is
    // reached from that teardown and from janitors that act for no
    // connection; only the former has a principal to leave a room under.
    static ENDING_OCCUPANT: Option<EndingOccupant>;
}

/// Leave one remote room through the room-request mailbox, as the ending
/// connection. `true` means the mailbox carries the leave (or refused it
/// with the requester's answer), so the relayed replay is not sent.
#[cfg(feature = "clustering")]
async fn commit_room_leave_for_ending_connection(
    state: &WebSocketState,
    jid: &FullJid,
    room: &BareJid,
    nick: &str,
    connection_generation: MembershipGenerationFilter,
) -> bool {
    use crate::ingress::room_request::RoomRequestCommit;
    let Ok(Some(ending)) = ENDING_OCCUPANT.try_with(Clone::clone) else {
        return false;
    };
    if !matches!(connection_generation, MembershipGenerationFilter::Only(generation) if generation == ending.occupancy)
    {
        return false;
    }
    match state
        .deps
        .protocol
        .ingress
        .commit_room_leave_at_connection_end(
            room.clone(),
            jid.clone(),
            nick,
            ending.occupancy,
            ending.principal,
        )
        .await
    {
        Ok(RoomRequestCommit::Committed(_) | RoomRequestCommit::Refused(_)) => true,
        Ok(RoomRequestCommit::NotCarried) => false,
        Err(error) => {
            warn!(%room, %jid, %error, "room leave was not committed to the mailbox; relaying it");
            false
        }
    }
}

/// Force-detach cleanup has a stricter completion boundary than ordinary
/// teardown: a cross-node resume waiter is acknowledged only after the actor
/// registry has synchronously observed the resource removal. Stale-actor
/// retirement is the exception: its already-running registry handler owns the
/// removal and waits for this cleanup acknowledgement.
pub(super) async fn cleanup_force_detach_connection_shutdown(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    conn: &mut WsConnState,
    superseded: bool,
    origin: waddle_xmpp::registry::ForceDetachOrigin,
) -> ConnectionShutdownOutcome {
    // A replacing bind and the account's retirement both end the binding
    // for good: nothing of it is left to resume.
    if origin.is_terminal() {
        if conn.sm_state.enabled {
            conn.begin_terminal_sm_recovery();
        } else if let Some(jid) = conn.phase.cleanup_jid().cloned() {
            conn.phase = ConnectionPhase::closing(Some(jid));
        }
    }
    let ending = EndingConnection::of(conn);
    #[cfg(feature = "clustering")]
    let occupant = EndingOccupant::of(conn);
    let teardown = Box::pin(cleanup_connection_shutdown_inner(
        state,
        outbound_rx,
        conn,
        superseded,
        Some(origin),
    ));
    #[cfg(feature = "clustering")]
    let teardown = ENDING_OCCUPANT.scope(occupant, teardown);
    let outcome = teardown.await;
    ending.finish(state, outcome).await;
    outcome
}

async fn cleanup_connection_shutdown_inner(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    conn: &mut WsConnState,
    superseded: bool,
    force_detach_origin: Option<waddle_xmpp::registry::ForceDetachOrigin>,
) -> ConnectionShutdownOutcome {
    // What the connection held is stamped by its own tenant.
    let shutdown_tenant = conn.tenant_context(state);
    // A durable resume that committed but never published its endpoint is
    // returned to the authority first: the session stays detached and
    // resumable, and this connection is cleaned up as one that never bound.
    // A resume whose outcome is still unknown is settled before that.
    super::stream_management::release_unresolved_resume(state, &mut conn.durable_sm).await;
    super::stream_management::abandon_unpublished_resume(state, conn).await;
    // A session the durable authority owns is detached, closed or left to its
    // new owner there. What remains for this function is the cleanup of a
    // connection without a stream-management session.
    match durable_sm::settle_owned_session(
        state,
        outbound_rx,
        conn,
        superseded,
        force_detach_origin,
    )
    .await
    {
        durable_sm::OwnedSessionTeardown::Finished(outcome) => return outcome,
        durable_sm::OwnedSessionTeardown::Ended => {
            // The authority has the session's custody. What follows treats
            // the connection as one whose stream closed without a session
            // to recover or detach, so none of the promotions below runs
            // beside the authority's transfer.
            conn.sm_recovery_required = false;
            conn.sm_state = waddle_xmpp::stream_management::StreamManagementState::new();
            if let Some(jid) = conn.phase.cleanup_jid().cloned() {
                conn.phase = ConnectionPhase::closing(Some(jid));
            }
        }
        durable_sm::OwnedSessionTeardown::Continue => {}
    }
    // Registry ownership protects the replacement's route, not the departing
    // occupancy. Every terminal path still owes its generation-scoped sweep.
    if superseded && !conn.sm_recovery_required {
        if let Some(jid) = conn.phase.cleanup_jid() {
            cleanup_terminal_muc_presence(state, jid, conn).await;
        }
        forget_terminal_ingress_stream_and_release_claim(state, &conn.sm_state).await;
        return ConnectionShutdownOutcome::NotPersisted;
    }
    // Note: we deliberately do NOT mirror `conn.phase` Closing into
    // the SM here — the drain loops below need the SM in `Ready`
    // phase so they can run the recipient pass on queued
    // `DeliveryKind::PeerStanza` values. Any explicit Closing
    // transition that needs to lock out late peer dispatches has
    // already happened via the post-`handle_xmpp_frame` mirror in
    // the main loop.

    let Some(jid) = conn.phase.cleanup_jid().cloned() else {
        return ConnectionShutdownOutcome::NotPersisted;
    };

    if superseded {
        return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
    }

    // Claim-loss teardown (an attached SM claim was demoted or terminally
    // released, so the live fence is already gone): a resumable detach is
    // doomed here — the fenced snapshot write fails `NotOwner` after
    // `store_session` has inserted the detached session in memory, leaving
    // the unacked queue neither durably resumable nor promoted. Route it
    // through terminal XEP-0198 §5 promotion instead. Deliberately
    // independent of both the force-detach origin
    // (`authoritative_force_detach_origin` can rank a queued
    // CrossNodeResume above the demotion's OwnerManagedRetirement) and of
    // whether a detach signal was observed at all: demotion's forget-first
    // signal window can race an ordinary socket or keepalive close, whose
    // cleanup arrives with no force-detach request yet consumed. Teardowns
    // that still hold a live fence keep their ordinary paths.
    if conn.sm_state.is_resumable()
        && !conn.sm_recovery_required
        && conn.sm_state.stream_id.as_deref().is_some_and(|stream_id| {
            state
                .deps
                .protocol
                .sm_session_registry
                .current_sm_claim_fence(stream_id)
                .is_none()
        })
    {
        conn.begin_terminal_sm_recovery();
        return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
    }

    let should_detach_for_resume = (conn.sm_state.is_resumable()
        && !matches!(conn.phase, ConnectionPhase::Closing { .. }))
        || conn.sm_recovery_required;

    if should_detach_for_resume {
        if conn.registry_owner.is_none() {
            if conn.sm_recovery_required {
                return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
            }
            conn.pending_resume_stream_id = None;
            conn.pending_resume_h = None;
        }
        let Some(owner) = conn.registry_owner.as_ref() else {
            debug!(jid = %jid, "Skipped SM detach for connection without registry ownership");
            cleanup_terminal_muc_presence(state, &jid, conn).await;
            forget_terminal_ingress_stream_and_release_claim(state, &conn.sm_state).await;
            return ConnectionShutdownOutcome::NotPersisted;
        };
        let presence_state = state.deps.protocol.connection_registry.presence_state(&jid);
        let Some(entry) = state
            .deps
            .protocol
            .connection_registry
            .entry_if_owner(&jid, owner)
        else {
            if conn.sm_recovery_required {
                return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
            }
            // No pre-drain claim deferral here: the release-retry janitor
            // could release the deferred fence while admitted shadow
            // submissions still hold it. `forget_terminal_ingress_stream_and_
            // release_claim` drains to idle first and then terminalizes the
            // exact claim itself.
            debug!(jid = %jid, "Skipped SM detach for non-owned registry entry");
            cleanup_terminal_muc_presence(state, &jid, conn).await;
            forget_terminal_ingress_stream_and_release_claim(state, &conn.sm_state).await;
            return ConnectionShutdownOutcome::NotPersisted;
        };

        let carbons_enabled = conn.carbons_enabled;
        let presence_available = entry.is_presence_available();
        // Obligations drained before the detached session exists; the session
        // store below proves them in the same write (issue #1789).
        let mut drained_appends = Vec::new();
        if !conn.sm_recovery_required {
            // Entries the live handler recorded before a failed or unacknowledged
            // write never pass through a drain; prove their obligations too.
            super::drain_append::reserve_live_recorded(
                state,
                &mut conn.sm_state,
                &mut drained_appends,
            )
            .await;
            // First detach drain: snapshot whatever's already in the
            // channel into the unacked queue. No detached_stream_id yet
            // because we haven't decided to store the detached session.
            drain_outbound_into_replay(
                state,
                conn.state_machine.as_mut(),
                &mut conn.sm_state,
                conn.authenticated_session.as_ref(),
                outbound_rx,
                ReplayDrainSink {
                    detached_stream_id: None,
                    bound_resource: Some(&jid),
                    pending_row_policy: PendingRowDrainPolicy::PreserveForReplay,
                    drained_appends: &mut drained_appends,
                },
            )
            .await;
        }
        let user_id = conn
            .authenticated_session
            .as_ref()
            .map(|session| session.user_jid.to_string())
            .unwrap_or_else(|| jid.to_bare().to_string());
        let detached_snapshot = waddle_xmpp::stream_management::DetachedSessionSnapshot {
            user_id,
            jid: jid.clone(),
            occupancy_session: conn.occupancy_session,
            carbons_enabled,
            roster_interested: conn.roster_interested,
            blocklist_interested: conn.blocklist_interested,
            presence_available,
            presence_show: presence_state
                .as_ref()
                .and_then(|state| state.show.as_deref())
                .and_then(sm_show_from_name),
            presence_status: presence_state
                .as_ref()
                .and_then(|state| state.status.clone()),
            presence_priority: presence_state
                .as_ref()
                .map(|state| state.priority)
                .unwrap_or_else(|| entry.presence_priority()),
            presence_payloads: presence_state
                .map(|state| state.payloads)
                .unwrap_or_default(),
            // The once-per-session claim state travels with the
            // detached session (not inferred from presence): a
            // session that went available then unavailable before
            // detaching keeps its consumed claim across resume.
            pending_subscribes_flushed: entry
                .pending_subscribes_flushed
                .load(std::sync::atomic::Ordering::Acquire),
        };
        if let Some(stream_id) = conn.sm_state.stream_id.as_deref() {
            let stream_id = waddle_xmpp::pending_delivery::SmSessionId::new(stream_id);
            if !state
                .deps
                .protocol
                .ingress
                .wait_for_stream_idle(&stream_id, std::time::Duration::from_secs(30))
                .await
            {
                warn!(
                    jid = %jid,
                    %stream_id,
                    "refusing resumable SM handoff with unfinished ingress authority work"
                );
                return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
            }
        }
        if let Some(mut detached) = conn.sm_state.to_detached_session(detached_snapshot.clone()) {
            detached.promotion_custody = promotion_capture_custody(conn);
            if conn.sm_recovery_required {
                // The batch writer stopped before accepting the unwritten
                // tail into the capped SM queue.  Persisting a resumable
                // snapshot here would let a later `<resume/>` claim a stream
                // whose response tail was never recorded.  Promote only the
                // already-recorded queue through the established recovery
                // chain, then close as non-resumable so that resume fails
                // deliberately instead of silently omitting that tail.
                warn!(
                    jid = %jid,
                    stream_id = %detached.stream_id,
                    recorded = detached.unacked_stanzas.len(),
                    "SM send-window deferred capacity exhausted; promoting recorded queue and invalidating resume"
                );
                // Stop accepting new routed work, then recover everything
                // already accepted by the bounded channel. The paused batch
                // suffix never entered that channel and remains deliberately
                // excluded; dropping accepted routed work here would be a
                // separate silent-loss path.
                return promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
            }
            let stream_id = detached.stream_id.clone();
            let Some(session) = conn.authenticated_session.as_ref() else {
                warn!(jid = %jid, "Refusing SM detach without an authenticated principal");
                return refuse_detach_without_principal(
                    state,
                    outbound_rx,
                    &jid,
                    conn,
                    vec![crate::sm_promotion::PromotionSessionGuard::new(
                        &state.deps.protocol.sm_session_registry,
                        detached,
                    )],
                    TerminalRowRecovery::default(),
                    TerminalRouteRemoval::NotAttempted,
                )
                .await;
            };
            let principal = match session.authenticated_principal_ref() {
                Ok(principal) => principal,
                Err(error) => {
                    warn!(jid = %jid, %error, "Refusing SM detach with an invalid persisted principal");
                    return refuse_detach_without_principal(
                        state,
                        outbound_rx,
                        &jid,
                        conn,
                        vec![crate::sm_promotion::PromotionSessionGuard::new(
                            &state.deps.protocol.sm_session_registry,
                            detached,
                        )],
                        TerminalRowRecovery::default(),
                        TerminalRouteRemoval::NotAttempted,
                    )
                    .await;
                }
            };
            match state
                .deps
                .protocol
                .sm_session_registry
                .store_session_with_drained_ingress_appends(
                    detached,
                    principal,
                    drained_appends
                        .into_iter()
                        .map(|drained| drained.0)
                        .collect(),
                )
                .await
            {
                Ok(waddle_xmpp::stream_management::StoredDetachedSession {
                    displaced,
                    unproven,
                }) => {
                    #[cfg(test)]
                    if let Ok((reached, release)) = POST_DETACH_STORE_GATE.try_with(Clone::clone) {
                        reached.notify_one();
                        release.notified().await;
                    }
                    if !unproven.is_empty() {
                        // Either a racing keyed writer won between the drain's
                        // ledger read and this store, or the store was skipped for
                        // an in-flight resume claim. No proof exists either way.
                        warn!(
                            count = unproven.len(),
                            "drained ingress obligations were not proven with the session store; at-least-once"
                        );
                    }
                    // Issue #1097: sessions the registry displaced to make
                    // room (max_sessions overflow, or a stale detached
                    // stream for this same JID) carry unacked queues that
                    // must run the XEP-0198 §5 promote → confirm chain
                    // instead of being dropped. Promote before anything
                    // else in this arm — the early-return below must not
                    // skip it.
                    if !displaced.is_empty() {
                        crate::sm_promotion::promote_displaced_sessions(
                            displaced.clone(),
                            DisplacedPromotionDeps {
                                sm_registry: &state.deps.protocol.sm_session_registry,
                                connection_registry: &state.deps.protocol.connection_registry,
                                user_registry: &state.deps.protocol.user_registry,
                                pending_storage: &state.deps.protocol.pending_delivery_storage,
                                blocking_storage: state.deps.protocol.blocking_storage.as_ref(),
                                server_domain: shutdown_tenant.domain(),
                            },
                        )
                        .await;
                        for dead in displaced {
                            cleanup_invalidated_detached_session(state, dead, None).await;
                        }
                    }
                    if withdraw_binding(state, &jid, owner).is_none() {
                        // Ownership moved: the same client fresh-bound on a
                        // newer connection before this cleanup stored its
                        // detached session, so the newer bind's
                        // invalidation pass never saw this stream. The
                        // just-stored session still carries the unacked
                        // queue — run the XEP-0198 §5 promote →
                        // confirm_drained chain on it (issue #1097
                        // displaced contract) instead of erasing it, or
                        // the queue is lost with no promotion.
                        debug!(
                            jid = %jid,
                            stream_id = %stream_id,
                            "detached SM session lost ownership race; promoting its queue"
                        );
                        match state
                            .deps
                            .protocol
                            .sm_session_registry
                            .displace_stored_session_if_unclaimed(&stream_id)
                            .await
                        {
                            Ok(Some(displaced)) => {
                                let outcome = crate::sm_promotion::promote_displaced_sessions(
                                    vec![displaced],
                                    DisplacedPromotionDeps {
                                        sm_registry: &state.deps.protocol.sm_session_registry,
                                        connection_registry: &state
                                            .deps
                                            .protocol
                                            .connection_registry,
                                        user_registry: &state.deps.protocol.user_registry,
                                        pending_storage: &state
                                            .deps
                                            .protocol
                                            .pending_delivery_storage,
                                        blocking_storage: state
                                            .deps
                                            .protocol
                                            .blocking_storage
                                            .as_ref(),
                                        server_domain: shutdown_tenant.domain(),
                                    },
                                )
                                .await;
                                for completed in outcome.completed_stream_ids() {
                                    retire_ingress_stream(
                                        state,
                                        &waddle_xmpp::pending_delivery::SmSessionId::new(completed),
                                    )
                                    .await;
                                }
                                cleanup_terminal_muc_presence(state, &jid, conn).await;
                            }
                            // An in-flight resume can already own this exact
                            // generation. Only a displaced snapshot is terminal.
                            Ok(None) => {}
                            Err(error) => {
                                warn!(
                                    jid = %jid,
                                    stream_id = %stream_id,
                                    error = %error,
                                    "ownership-moved detach: displace failed; durable rows \
                                     remain for janitor/restart retry"
                                );
                            }
                        }
                        return ConnectionShutdownOutcome::NotPersisted;
                    }
                    let owner = *owner;
                    return finish_detached_route(
                        state,
                        conn,
                        outbound_rx,
                        DetachedRoute {
                            jid: jid.clone(),
                            owner: &owner,
                            force_detach_origin,
                            detached_stream_id: Some(&stream_id),
                            stream_label: &stream_id,
                        },
                    )
                    .await;
                }
                Err(err) => {
                    warn!(jid = %jid, error = %err, "Failed to detach SM session; falling back to full cleanup");
                    // Owned copy so the terminal-promotion fallback below can
                    // borrow `conn` mutably while the arm keeps its owner token.
                    let owner_token = *owner;
                    let owner = &owner_token;
                    // Unregister the route BEFORE the awaited shadow drain:
                    // this receiver is never drained or promoted again, so
                    // every stanza routing could still enqueue during the
                    // drain would be silently dropped on task exit.
                    let detach_fail_removed = withdraw_binding(state, &jid, owner).is_some();
                    // The failed fenced store has already inserted the
                    // detached session into the in-memory registry (the
                    // durable snapshot rolled back), so a fence check that
                    // raced a demotion would otherwise strand the unacked
                    // queue memory-only. Take exactly THIS stream's detached
                    // session back out and run the XEP-0198 §5 promote →
                    // confirm chain on it (#1097 contract) — the safety net
                    // for every check-then-act window around detach. Scoped
                    // to the failed stream on purpose: a JID-wide
                    // invalidation could sweep a cross-node replacement's
                    // freshly stored snapshot for the same FullJid.
                    let mut recovered_any = false;
                    let mut promotion_retrying = false;
                    match displace_failed_detach_snapshot(
                        state,
                        &waddle_xmpp::pending_delivery::SmSessionId::new(stream_id.as_str()),
                    )
                    .await
                    {
                        Ok(stranded) if !stranded.is_empty() => {
                            recovered_any = true;
                            let promotion_outcome =
                                crate::sm_promotion::promote_displaced_sessions(
                                    stranded.clone(),
                                    DisplacedPromotionDeps {
                                        sm_registry: &state.deps.protocol.sm_session_registry,
                                        connection_registry: &state
                                            .deps
                                            .protocol
                                            .connection_registry,
                                        user_registry: &state.deps.protocol.user_registry,
                                        pending_storage: &state
                                            .deps
                                            .protocol
                                            .pending_delivery_storage,
                                        blocking_storage: state
                                            .deps
                                            .protocol
                                            .blocking_storage
                                            .as_ref(),
                                        server_domain: shutdown_tenant.domain(),
                                    },
                                )
                                .await;
                            promotion_retrying = promotion_outcome.is_retrying(&stream_id);
                            for dead in stranded {
                                if !promotion_outcome.is_retrying(&dead.stream_id) {
                                    cleanup_invalidated_detached_session(state, dead, None).await;
                                }
                            }
                            if promotion_outcome.queued_pending_rows() {
                                // Same race as the terminal-recovery path: a
                                // same-user replacement binding during the
                                // promotion await can spend its once-only
                                // offline flush before the row insert
                                // commits — re-drive the queued rows onto
                                // the live replacement.
                                redrive_terminal_pending_rows_to_live_resource(
                                    state,
                                    &jid.to_bare(),
                                )
                                .await;
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            warn!(
                                jid = %jid,
                                %error,
                                "failed to reclaim stranded detached sessions after detach failure"
                            );
                        }
                    }
                    if recovered_any && !promotion_retrying {
                        forget_terminal_ingress_stream_and_release_claim(state, &conn.sm_state)
                            .await;
                    }
                    if !recovered_any {
                        // Nothing came back from displacement: either the
                        // store failed before its in-memory insert, or a
                        // concurrent demotion swept the non-durable snapshot
                        // out of the pool before this arm ran. The
                        // connection's own SM state still holds the unacked
                        // queue — promote it terminally rather than lose it.
                        // Deliberately NOT an early return: unlike the
                        // superseded promotion paths, no replacement owns
                        // this connection's MUC/caps/actor-tree cleanup, so
                        // the rest of this arm must still run (the route was
                        // already unregistered above, so the promotion's own
                        // owner-gated unregister is a no-op).
                        conn.begin_terminal_sm_recovery();
                        let _ = promote_terminal_recovery(state, outbound_rx, &jid, conn).await;
                    }
                    let cleanup_origin = clustered_cleanup_origin(state, &jid, owner).await;
                    if detach_fail_removed {
                        // The leave is generation-scoped (#1703): a same-FullJID
                        // replacement that bound during the long awaits above
                        // keeps every room it re-joined (`Superseded`), and the
                        // rooms it did NOT re-join are exactly the ones only this
                        // old session can converge — so the sweep always runs.
                        cleanup_muc_presence_with_origin(
                            state,
                            &jid,
                            LeaveSessionSelector::Generation(conn.occupancy_session),
                            cleanup_origin.as_ref(),
                            LocalSweep {
                                remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                                recording: SweepFailureRecording::RecordSweep,
                                scope: LocalRoomSweepScope::EveryRoom,
                                removal: MucRemovalCause::Voluntary,
                            },
                        )
                        .await;
                        // ADR-0017 Phase 1: mirror the unregister into the
                        // actor tree on the SM-detach-failure fallback. This
                        // session is never stored, so no SM-expiry janitor
                        // will ever converge it — without this mirror the
                        // resource leaks in the actor tree forever. Owner-gated
                        // (the same token that owned the DashMap slot) so a
                        // superseding newcomer's actor-tree entry is not clobbered.
                        retire_binding(state, &jid, owner).await;
                        retire_remote_binding(state, &jid, owner).await;
                    }
                    // PR #438 review (Copilot): when SM detachment
                    // fails we fall back to a full unregister, so the
                    // caps resource→ver mapping AND any pending
                    // disco#info resolution must be cleared too —
                    // otherwise stale state lingers indefinitely. A live
                    // replacement re-published its own caps at bind, so
                    // this FullJID-keyed resource stays replacement-gated
                    // (the MUC sweep itself is generation-scoped and is not).
                    let replacement_bound_during_recovery = state
                        .deps
                        .protocol
                        .connection_registry
                        .entry(&jid)
                        .is_some();
                    if !replacement_bound_during_recovery {
                        state.deps.protocol.caps_resolver.drop_resource(&jid);
                        // The session was not stored for resumption, so it
                        // ended for good and leaves its remote rooms.
                        leave_remote_rooms_if_no_replacement(state, &jid).await;
                    }
                    if !detach_fail_removed {
                        cleanup_muc_presence(
                            state,
                            &jid,
                            LeaveSessionSelector::Generation(conn.occupancy_session),
                            MucRemovalCause::Voluntary,
                        )
                        .await;
                    }
                    return ConnectionShutdownOutcome::NotPersisted;
                }
            }
        }
    }

    let removed = conn
        .registry_owner
        .as_ref()
        .and_then(|owner| withdraw_binding(state, &jid, owner).map(|entry| (entry, *owner)));
    if let Some((removed_entry, owner)) = removed {
        // Capture presence availability from the entry we just owned and
        // removed — NOT from a fresh registry lookup, which after the
        // unregister could only observe a replacement connection's state.
        // The flag is only true if this session actually sent initial
        // available presence (RFC 6121 §4.2.2) and did not retract it.
        let was_presence_available = removed_entry.is_presence_available();
        let cleanup_origin = clustered_cleanup_origin(state, &jid, &owner).await;
        // XEP-0115 §6: drop the per-resource caps mapping for this
        // resource. The hash-keyed `CapsCache` itself stays warm so
        // a future session reusing the same `(hash, ver)` short-
        // circuits the disco#info round-trip.
        state.deps.protocol.caps_resolver.drop_resource(&jid);
        info!(jid = %jid, "WebSocket connection unregistered");
        broadcast_unavailable_if_no_replacement(state, &jid, was_presence_available).await;
        cleanup_muc_presence_with_origin(
            state,
            &jid,
            LeaveSessionSelector::Generation(conn.occupancy_session),
            cleanup_origin.as_ref(),
            LocalSweep {
                remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                recording: SweepFailureRecording::RecordSweep,
                scope: LocalRoomSweepScope::EveryRoom,
                removal: MucRemovalCause::Voluntary,
            },
        )
        .await;
        // ADR-0017 Phase 1: mirror the unregister into the actor tree on
        // the dominant disconnect teardown path. Owner-gated (the same token
        // that owned the DashMap entry) so a superseding newcomer that
        // already replaced this FullJid's actor-tree entry is not clobbered.
        retire_binding(state, &jid, &owner).await;
        retire_remote_binding(state, &jid, &owner).await;
    } else {
        cleanup_terminal_muc_presence(state, &jid, conn).await;
        debug!(jid = %jid, "Skipped registry cleanup for non-owned registry entry");
    }
    // Every path reaching here is a non-detach (full-cleanup or no-op)
    // teardown — never a persisted resumable snapshot.
    forget_terminal_ingress_stream_and_release_claim(state, &conn.sm_state).await;
    ConnectionShutdownOutcome::NotPersisted
}

/// The route of a session whose detach is stored.
struct DetachedRoute<'a> {
    jid: FullJid,
    owner: &'a waddle_xmpp::registry::LocalConnectionBindingId,
    force_detach_origin: Option<waddle_xmpp::registry::ForceDetachOrigin>,
    /// The stored in-memory session late frames are appended to, if any.
    detached_stream_id: Option<&'a str>,
    /// The session's name in logs.
    stream_label: &'a str,
}

/// Remove a detached session's route once its detach is stored, and record
/// what its endpoint accepted meanwhile.
///
/// The actor-tree entry and the remote mirror are pruned, the endpoint is
/// closed and drained a second time, and a force-detach whose origin needs
/// it waits for the account's actor to observe the removal. Late frames are
/// appended to the stored in-memory session the route names; without one
/// they are recorded in the connection's queue only.
async fn finish_detached_route(
    state: &WebSocketState,
    conn: &mut WsConnState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    route: DetachedRoute<'_>,
) -> ConnectionShutdownOutcome {
    let DetachedRoute {
        jid,
        owner,
        force_detach_origin,
        detached_stream_id,
        stream_label,
    } = route;
    let force_detach = force_detach_origin.is_some();
    // ADR-0017 Phase 1: prune the actor-tree entry at detach
    // (Greptile review on PR #1177). We just removed the DashMap
    // routing entry and are about to close this resource's
    // channel; the actor entry is no longer live-routable.
    // Keeping it would LEAK: a later SM-expiry cannot converge
    // it — the janitor's `unregister` returns `None` (the
    // DashMap entry is already gone) so its mirror never fires.
    // Detached delivery is sourced from the SM session registry
    // (not the actor), and a successful resume re-registers a
    // fresh entry via `register_bound_connection_after_frame` →
    // `mirror_register`, so pruning here does not affect resume.
    // Owner-gated so a superseding newcomer is untouched.
    if !force_detach {
        retire_binding(state, &jid, owner).await;
    }
    #[cfg(feature = "clustering")]
    let remote_unregister_outcome = retire_remote_binding(state, &jid, owner).await;
    #[cfg(not(feature = "clustering"))]
    retire_remote_binding(state, &jid, owner).await;
    outbound_rx.close();
    // Second detach drain: anything that arrived
    // between the first drain and the registry
    // unregister. With the detached session stored,
    // we record both into the per-connection unacked
    // queue AND the detached stream's replay buffer.
    drain_outbound_into_replay(
        state,
        conn.state_machine.as_mut(),
        &mut conn.sm_state,
        conn.authenticated_session.as_ref(),
        outbound_rx,
        ReplayDrainSink {
            detached_stream_id,
            bound_resource: Some(&jid),
            pending_row_policy: PendingRowDrainPolicy::PreserveForReplay,
            drained_appends: &mut Vec::new(),
        },
    )
    .await;
    if force_detach_origin.is_some_and(force_detach_requires_actor_unregister) {
        let outcome = retry_force_detach_busy_unregister(|| async {
            state
                .deps
                .protocol
                .user_registry
                .ask(
                    waddle_xmpp::registry::user_registry::UnregisterAndReleaseIfEmptyWithoutPendingRecord {
                        jid: jid.clone(),
                        owner: Some(*owner),
                    },
                )
                .mailbox_timeout(std::time::Duration::from_secs(2))
                .reply_timeout(std::time::Duration::from_secs(2))
                .await
        })
        .await;
        match outcome {
            Ok(
                waddle_xmpp::registry::UnregisterAndReleaseOutcome::Released
                | waddle_xmpp::registry::UnregisterAndReleaseOutcome::RetainedLiveResources
                | waddle_xmpp::registry::UnregisterAndReleaseOutcome::AlreadyAbsent,
            ) => {}
            Ok(waddle_xmpp::registry::UnregisterAndReleaseOutcome::RetryableFailure(reason)) => {
                let recorded = state
                    .deps
                    .protocol
                    .user_registry
                    .ask(waddle_xmpp::registry::RecordPendingUserUnregister {
                        jid: jid.clone(),
                        owner: Some(*owner),
                    })
                    .mailbox_timeout(std::time::Duration::from_secs(2))
                    .reply_timeout(std::time::Duration::from_secs(2))
                    .await;
                match recorded {
                    Ok(()) => warn!(?reason, "force-detach UserActor unregister remained busy after bounded retries; recorded janitor retry"),
                    Err(record_error) => {
                        warn!(?reason, ?record_error, "force-detach UserActor unregister retry could not be recorded");
                        return ConnectionShutdownOutcome::NotPersisted;
                    }
                }
            }
            Err(error) => {
                // The ask may have timed out before entering the actor OR after
                // its handler committed. Submit a second, ordered actor ask so
                // either case leaves an exact pending-unregister record before
                // this force-detach cleanup returns and its ack can be sent.
                let recorded = state
                    .deps
                    .protocol
                    .user_registry
                    .ask(waddle_xmpp::registry::RecordPendingUserUnregister {
                        jid: jid.clone(),
                        owner: Some(*owner),
                    })
                    .mailbox_timeout(std::time::Duration::from_secs(2))
                    .reply_timeout(std::time::Duration::from_secs(2))
                    .await;
                match recorded {
                    Ok(()) => warn!(?error, "force-detach UserActor unregister ask outcome was ambiguous; recorded janitor retry"),
                    Err(record_error) => {
                        // Do not claim a successful detach to the remote resume
                        // waiter when this actor is unavailable to retain the
                        // convergence obligation. The persisted snapshot remains
                        // available to its normal retry path.
                        warn!(?error, ?record_error, "force-detach UserActor unregister retry could not be recorded");
                        return ConnectionShutdownOutcome::NotPersisted;
                    }
                }
            }
        }
        #[cfg(feature = "clustering")]
        if !remote_unregister_outcome.permits_detached_force_ack() {
            warn!(
                jid = %jid,
                stream_id = %stream_label,
                ?remote_unregister_outcome,
                "force-detach remote owner unregister lacked cleanup proof"
            );
            return ConnectionShutdownOutcome::NotPersisted;
        }
    }
    // Remove the routing entry only — the MUC occupant
    // slot stays. On a successful resume we'll re-register
    // the same FullJid and presence is preserved.
    info!(
        jid = %jid,
        stream_id = %stream_label,
        "SM session detached; awaiting resume"
    );
    ConnectionShutdownOutcome::Detached
}

/// Take the failed detach store's stranded in-memory snapshot back out for
/// terminal promotion, riding out a transient concurrent resume: a reconnect
/// can claim the just-inserted snapshot between the failed write and this
/// call, but with no durable rows that resume fails and its guard restores
/// the snapshot to `sessions`, where a retry displaces it. A resume that is
/// still holding the claim when the budget expires owns the snapshot's
/// lifecycle (its own failure path restores-and-releases).
async fn displace_failed_detach_snapshot(
    state: &WebSocketState,
    stream_id: &waddle_xmpp::pending_delivery::SmSessionId,
) -> Result<
    Vec<waddle_xmpp::stream_management::DetachedSession>,
    waddle_xmpp::stream_management::SmRegistryError,
> {
    // Budget must outlast a concurrent resume's bounded claim acquisition
    // (the 5s claim-ask class of timeouts) plus its failed durable-principal
    // lookup, so the retry observes the resume guard restoring the snapshot
    // instead of expiring first.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let displaced = state
            .deps
            .protocol
            .sm_session_registry
            .displace_stored_session_if_unclaimed(stream_id.as_str())
            .await?;
        if let Some(session) = displaced {
            return Ok(vec![session]);
        }
        let claimed = state
            .deps
            .protocol
            .sm_session_registry
            .peek_session(stream_id.as_str())
            .await?
            .is_none();
        if claimed && tokio::time::Instant::now() < deadline {
            // Absent from the detached pool: either a concurrent resume
            // holds it (retry — its failure restores the snapshot) or it
            // was never inserted (the store failed before the in-memory
            // insert); the retry budget distinguishes the two cheaply.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }
        return Ok(Vec::new());
    }
}

async fn forget_terminal_ingress_stream_and_release_claim(
    state: &WebSocketState,
    sm_state: &waddle_xmpp::stream_management::StreamManagementState,
) {
    let Some(stream_id) = forget_terminal_ingress_stream_and_wait(state, sm_state).await else {
        return;
    };
    state
        .deps
        .protocol
        .sm_session_registry
        .release_attached_session_claim(&stream_id)
        .await;
    retire_ingress_stream(state, &stream_id).await;
}

async fn forget_terminal_ingress_stream_and_wait(
    state: &WebSocketState,
    sm_state: &waddle_xmpp::stream_management::StreamManagementState,
) -> Option<waddle_xmpp::pending_delivery::SmSessionId> {
    // Finish admitted commits before releasing the claim and retiring its refs.
    let session_id =
        waddle_xmpp::pending_delivery::SmSessionId::new(sm_state.stream_id.as_deref()?);
    while !state
        .deps
        .protocol
        .ingress
        .wait_for_stream_idle(&session_id, std::time::Duration::from_secs(30))
        .await
    {
        warn!(
            %session_id,
            "terminal SM cleanup is still waiting for admitted ingress authority work to drain"
        );
    }
    Some(session_id)
}

/// Promote terminal recovery without creating a resumable snapshot. This is
/// also safe after an ownership race because pending delivery is bare-JID
/// keyed and [`refuse_detach_without_principal`] owner-gates all live-entry
/// teardown.
enum TerminalRouteRemoval {
    NotAttempted,
    Attempted(Option<(bool, waddle_xmpp::registry::LocalConnectionBindingId)>),
}

struct TerminalRecoverySessionResult<'a> {
    custody: PromotionSessionGuard<'a>,
    released_pending_rows: bool,
    queued_pending_rows: bool,
    release_failed_pending_rows: bool,
    prefix_redrive_aborted: bool,
}

/// Row-recovery facts a terminal cleanup carries into
/// [`refuse_detach_without_principal`] so the promotion aftermath can
/// re-drive or retain durable rows correctly.
#[derive(Default)]
struct TerminalRowRecovery {
    /// Sequence-bound rows were released back to bare-JID pending
    /// delivery (or row-backed channel entries released individually).
    released_rows: bool,
    /// Known sequence-bound rows failed to release and stay claimed by
    /// the dead stream until promotion's `release_claim` frees them.
    release_failed_known_rows: bool,
    /// Row ownership could not be discovered at all; the session's
    /// queue must stay out of promotion until a retry re-discovers it.
    ownership_unknown: bool,
    /// Promotion inserted fresh `pending_delivery` rows whose
    /// online-resource snapshot may have missed a concurrently binding
    /// replacement.
    queued_pending_rows: bool,
    /// A re-drive inside the recovery session aborted with entries retained
    /// behind the stuck row — final promotion must defer too.
    redrive_aborted: bool,
}

/// A terminal session owes this sweep even after losing its registry token.
/// The room actor compares the exact generation before changing occupancy.
async fn cleanup_terminal_muc_presence(state: &WebSocketState, jid: &FullJid, conn: &WsConnState) {
    cleanup_muc_presence(
        state,
        jid,
        LeaveSessionSelector::Generation(conn.occupancy_session),
        MucRemovalCause::Voluntary,
    )
    .await;
}

pub(crate) async fn retire_occupancy_before_bind(
    state: &WebSocketState,
    jid: &FullJid,
    generation: waddle_xmpp_core::OccupancySessionGeneration,
) -> bool {
    cleanup_muc_presence_with_origin(
        state,
        jid,
        LeaveSessionSelector::Generation(generation),
        None,
        LocalSweep {
            remote_retry: RemoteCleanupRetryPolicy::ImmediateExactGeneration,
            attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
            recording: SweepFailureRecording::RecordSweep,
            scope: LocalRoomSweepScope::EveryRoom,
            removal: MucRemovalCause::Voluntary,
        },
    )
    .await
}

/// Called only after the owning socket's entire shutdown has returned. A
/// missing routing entry or a force-detach reply is not this boundary.
pub(super) async fn finish_socket_cleanup(
    state: &WebSocketState,
    conn: &WsConnState,
    outcome: ConnectionShutdownOutcome,
) {
    use waddle_xmpp::registry::SocketCleanupState;
    let (Some(lifecycle), Some(jid)) = (&conn.socket_lifecycle, conn.phase.cleanup_jid()) else {
        conn.live_resume_control.finish();
        return;
    };
    let completion = if outcome == ConnectionShutdownOutcome::Detached {
        SocketCleanupState::Detached
    } else if cleanup_muc_presence(
        state,
        jid,
        LeaveSessionSelector::Generation(lifecycle.generation),
        MucRemovalCause::Voluntary,
    )
    .await
    {
        SocketCleanupState::Retired
    } else {
        SocketCleanupState::CleanupPending
    };
    lifecycle.finish(completion);
    state
        .deps
        .protocol
        .connection_registry
        .prune_completed_bind(jid);
    conn.live_resume_control.finish();
}

async fn promote_terminal_recovery(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    jid: &FullJid,
    conn: &mut WsConnState,
) -> ConnectionShutdownOutcome {
    // Cleanup reaches terminal recovery from several mutually exclusive
    // branches. Keep its inventory and replay futures out of each branch's
    // inline state so polling cleanup stays within the thread's stack budget.
    Box::pin(promote_terminal_recovery_inner(
        state,
        outbound_rx,
        jid,
        conn,
    ))
    .await
}

fn promotion_capture_custody(
    conn: &WsConnState,
) -> waddle_xmpp::stream_management::PromotionCaptureCustody {
    match conn.sm_ingress_fence.as_ref() {
        Some(fence) => {
            waddle_xmpp::stream_management::PromotionCaptureCustody::claimed(fence.clone())
        }
        None => waddle_xmpp::stream_management::PromotionCaptureCustody::unproven(),
    }
}

async fn promote_terminal_recovery_inner(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    jid: &FullJid,
    conn: &mut WsConnState,
) -> ConnectionShutdownOutcome {
    #[cfg(feature = "test-support")]
    super::characterization_seams::observe_connection_promotion(jid);
    let detached_snapshot = terminal_recovery_snapshot(jid, conn);
    let Some(mut detached) = conn.sm_state.to_detached_session(detached_snapshot.clone()) else {
        cleanup_terminal_muc_presence(state, jid, conn).await;
        // Nothing can resume this session, so it leaves its remote rooms,
        // unless a replacement holds its full JID by now. Its own binding
        // may still be published here; that one is not a replacement.
        leave_remote_rooms_unless_replaced(state, jid, conn.registry_owner.as_ref()).await;
        super::stream_management::defer_superseded_sm_claim(state, &conn.sm_state);
        return ConnectionShutdownOutcome::NotPersisted;
    };
    detached.promotion_custody = promotion_capture_custody(conn);
    // Capture every already-recorded terminal frame before any backend await.
    capture_terminal_recovery_backlog(conn, &mut detached, detached_snapshot);
    let mut custody =
        PromotionSessionGuard::new(&state.deps.protocol.sm_session_registry, detached);
    let inventory_ready = match custody.register_inventory().await {
        Ok(()) => true,
        Err(error) => {
            warn!(stream_id = %custody.session().stream_id, %error,
                "terminal cleanup could not establish durable custody; deferring source release");
            false
        }
    };
    let row_release = if inventory_ready {
        // The captured queue is durable and guarded before waiting for admitted
        // ingress commits to quiesce; no source is released or promoted yet.
        let _ = forget_terminal_ingress_stream_and_wait(state, &conn.sm_state).await;
        crate::sm_promotion::release_row_backed_replay_copies(
            &state.deps.protocol.sm_session_registry,
            &state.deps.protocol.pending_delivery_storage,
            custody.session_mut(),
        )
        .await
    } else {
        RowBackedReleaseOutcome {
            ownership_unknown: true,
            ..Default::default()
        }
    };
    // Overflow promotion can route directly to another resource. Remove this
    // terminal connection first, otherwise an exact-FullJID route can select
    // its already-closed channel and prevent the RFC 6121 bare-JID fallback.
    // The owner token keeps a same-FullJID replacement untouched.
    let terminal_route_removed = conn.registry_owner.as_ref().and_then(|owner| {
        conn.sm_recovery_required.then(|| {
            withdraw_binding(state, jid, owner).map(|entry| (entry.is_presence_available(), *owner))
        })?
    });
    // Settle released rows BEFORE any incremental promotion can run: the
    // prefix path awaits blocklist/tombstone reads during which a
    // replacement can bind, and a later stanza delivered live there would
    // overtake the released earlier row. An aborted re-drive suppresses the
    // incremental path the same way ownership_unknown does.
    let released_redrive_aborted = row_release.released_rows
        && redrive_terminal_pending_rows_to_live_resource(state, &jid.to_bare())
            .await
            .blocks_promotion();
    // With row ownership unknown, neither the prefix nor the per-item
    // overflow promotion may run: unidentified row-backed replay copies
    // would be promoted as fresh work. The drain still releases channel
    // entries that carry their own explicit row id (ownership known).
    let recovery = terminal_recovery_session(
        state,
        outbound_rx,
        conn,
        custody,
        terminal_route_removed.is_some()
            && !row_release.ownership_unknown
            && !released_redrive_aborted
            // A known row whose release failed stays claimed until the
            // settled promotion's release_claim; incremental promotion would
            // deliver later entries to a live replacement ahead of it, and
            // the post-claim re-drive cannot repair that inversion.
            && !row_release.release_failed_known_rows,
    )
    .await;
    refuse_detach_without_principal(
        state,
        outbound_rx,
        jid,
        conn,
        vec![recovery.custody],
        TerminalRowRecovery {
            released_rows: row_release.released_rows || recovery.released_pending_rows,
            release_failed_known_rows: row_release.release_failed_known_rows
                || recovery.release_failed_pending_rows,
            ownership_unknown: row_release.ownership_unknown,
            queued_pending_rows: recovery.queued_pending_rows,
            redrive_aborted: recovery.prefix_redrive_aborted || released_redrive_aborted,
        },
        TerminalRouteRemoval::Attempted(terminal_route_removed),
    )
    .await
}

#[derive(Clone)]
struct LivePendingFlushTarget {
    resource: FullJid,
    owner: waddle_xmpp::registry::LocalConnectionBindingId,
    sm_session: Option<waddle_xmpp::pending_delivery::SmSessionId>,
}

fn preferred_live_pending_flush_target(
    registry: &waddle_xmpp::registry::ConnectionRegistry,
    recipient: &BareJid,
) -> Option<LivePendingFlushTarget> {
    let mut resources = registry
        .available_resources_for_user(recipient)
        .into_iter()
        // Match the XEP-0160/RFC 6121 gate in the normal initial-presence
        // flush: a negative-priority resource is available for presence, but
        // must not receive bare-JID/offline delivery.
        .filter(|(_, priority)| *priority >= 0)
        .collect::<Vec<_>>();
    resources.sort_by(|(left_jid, left_priority), (right_jid, right_priority)| {
        right_priority
            .cmp(left_priority)
            .then_with(|| left_jid.to_string().cmp(&right_jid.to_string()))
    });
    resources.into_iter().find_map(|(resource, _)| {
        registry.entry(&resource).and_then(|entry| {
            // The availability snapshot above and this entry lookup are
            // two reads: the resource can go unavailable/negative or a
            // silent same-FullJID replacement can register in between.
            // Revalidate on the entry actually adopted, otherwise the
            // flush would owner-gate successfully against a resource
            // that RFC 6121/XEP-0160 exclude from offline delivery.
            if !entry.is_locally_hosted()
                || !entry.is_presence_available()
                || entry.presence_priority() < 0
            {
                return None;
            }
            Some(LivePendingFlushTarget {
                resource,
                owner: entry.binding_id(),
                sm_session: entry.sm_stream_id(),
            })
        })
    })
}

/// Terminal recovery can release sequence-bound `pending_delivery` rows back
/// to bare-JID storage — and promotion can insert fresh rows — after a newer
/// live resource has already spent its own once-per-session offline-flush
/// claim. Re-drive those rows directly to the current best live resource here
/// so they do not wait for a future presence update that may never arrive.
///
/// This intentionally does NOT touch RFC 6121 pending-subscribe delivery. That
/// queue is bare-JID scoped and persists until approval/denial; fresh sessions
/// already deliver it on their own initial available presence, and live
/// subscription traffic bypasses this cleanup path entirely.
/// Result of a terminal re-drive attempt, so callers can keep FIFO: while an
/// earlier released/queued row could NOT be enqueued to a live target, later
/// recovery traffic must not be promoted directly to that same target.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalRedriveOutcome {
    /// Rows were flushed (or none remained) — later promotion may proceed.
    Settled,
    /// No eligible live resource exists; later promotion also lands in
    /// durable storage behind the earlier rows, preserving order.
    NoLiveTarget,
    /// Dispatch order is blocked or cannot yet be established, or an earlier
    /// row awaits its writer. Missing ordering proof must retain the tail;
    /// it is not a failed promotion attempt and must not consume its cap.
    OrderingDeferred,
    /// A live target exists but storage or another flush failure prevents
    /// safely promoting later traffic.
    Aborted,
}

impl TerminalRedriveOutcome {
    pub(crate) fn blocks_promotion(self) -> bool {
        match self {
            Self::Aborted | Self::OrderingDeferred => true,
            Self::Settled | Self::NoLiveTarget => false,
        }
    }
}

pub(crate) async fn redrive_terminal_pending_rows_to_live_resource(
    state: &WebSocketState,
    recipient: &BareJid,
) -> TerminalRedriveOutcome {
    redrive_terminal_pending_rows_to_live_resource_with_cancel(
        state,
        recipient,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
}

pub(crate) async fn redrive_terminal_pending_rows_to_live_resource_with_cancel(
    state: &WebSocketState,
    recipient: &BareJid,
    cancel: tokio_util::sync::CancellationToken,
) -> TerminalRedriveOutcome {
    let blocking_storage: &std::sync::Arc<dyn waddle_xmpp::xep::xep0191::BlockingStorage> =
        &state.deps.protocol.blocking_storage;
    // A same-FullJID replacement can race the owner-gated send below. Retry
    // one fresh target selection in that case: the successor may already have
    // consumed its initial offline-flush CAS, which is exactly why terminal
    // recovery drives this path directly. The bound prevents cleanup from
    // chasing an unbounded stream of reconnects.
    let mut last_outcome = TerminalRedriveOutcome::Settled;
    for _ in 0..2 {
        if cancel.is_cancelled() {
            return TerminalRedriveOutcome::Aborted;
        }
        let Some(target) = preferred_live_pending_flush_target(
            &state.deps.protocol.connection_registry,
            recipient,
        ) else {
            // A remote mirror cannot carry this node's pending-row offer.
            // Its host must flush the prefix before later terminal traffic
            // may be promoted to that otherwise available resource.
            let registry = &state.deps.protocol.connection_registry;
            let remote_available = registry
                .available_resources_for_user(recipient)
                .into_iter()
                .any(|(resource, _)| {
                    registry.entry(&resource).is_some_and(|entry| {
                        !entry.is_locally_hosted()
                            && entry.is_presence_available()
                            && entry.presence_priority() >= 0
                    })
                });
            if !remote_available {
                return TerminalRedriveOutcome::NoLiveTarget;
            }
            return match state
                .deps
                .protocol
                .pending_delivery_storage
                .list(recipient)
                .await
            {
                Ok(rows) if rows.iter().any(|row| row.outbound_sequence.is_none()) => {
                    TerminalRedriveOutcome::OrderingDeferred
                }
                Ok(_) => TerminalRedriveOutcome::Settled,
                Err(error) => {
                    warn!(%recipient, %error, "terminal cleanup cannot inspect pending prefix before remote promotion");
                    TerminalRedriveOutcome::Aborted
                }
            };
        };
        let Some(entry) = state
            .deps
            .protocol
            .connection_registry
            .entry_if_owner(&target.resource, &target.owner)
        else {
            last_outcome = TerminalRedriveOutcome::OrderingDeferred;
            continue;
        };
        // Reserve retry custody before claiming rows. A concurrent terminal
        // pass cannot create work that would require a second sleeping pump.
        let Some(retry_lease) = entry.try_acquire_terminal_ordering_retry() else {
            return TerminalRedriveOutcome::OrderingDeferred;
        };
        // Remote senders' messages are delivered only while their domain
        // is still admitted (ADR-0020 D1; gate G18).
        super::s2s_accounts::forget_unadmitted_remote_messages(
            &state.deps.app_state,
            &state.hosted(),
            &state.deps.protocol.pending_delivery_storage,
            &state.deps.protocol.mam_storage,
            recipient,
        )
        .await;
        let resolver = MamArchiveResolver {
            mam_storage: std::sync::Arc::clone(&state.deps.protocol.mam_storage),
        };
        let recipient_tenant = state.tenant_of(recipient);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => return TerminalRedriveOutcome::Aborted,
            outcome = crate::pending_delivery::flush_for_resource(
                &state.deps.protocol.pending_delivery_storage,
                &state.deps.protocol.connection_registry,
                recipient,
                &target.resource,
                crate::pending_delivery::FlushContext {
                    server_domain: recipient_tenant.domain(),
                    sm_session: target.sm_session.as_ref(),
                    blocking_storage: Some(blocking_storage),
                    owner: Some(&target.owner),
                    archive_resolver: &resolver,
                    dispatch_gate: Some(state.deps.protocol.ingress.as_ref()),
                },
            ) => outcome,
        };
        let target_still_current = state
            .deps
            .protocol
            .connection_registry
            .entry_if_owner(&target.resource, &target.owner)
            .is_some();
        let ordering_deferred = outcome.deferred_ordering > 0;
        let retry_handoff = ordering_deferred || outcome.has_retry_work();
        if !target_still_current && (outcome.claimed > 0 || outcome.pushed > 0) {
            if retry_handoff && !cancel.is_cancelled() {
                spawn_terminal_pending_ordering_retry(
                    state,
                    target,
                    outcome,
                    retry_lease,
                    cancel.clone(),
                );
            }
            // Rows were claimed/pushed into a session that has since been
            // superseded: they sit in that session's channel until ITS
            // cleanup releases and re-drives them. Reporting Settled here
            // would let the caller promote later traffic to the successor
            // ahead of those rows — treat the attempt as aborted instead.
            return if ordering_deferred {
                TerminalRedriveOutcome::OrderingDeferred
            } else {
                TerminalRedriveOutcome::Aborted
            };
        }
        last_outcome = if ordering_deferred {
            TerminalRedriveOutcome::OrderingDeferred
        } else {
            terminal_reflush_outcome(state, recipient).await
        };
        if target_still_current && last_outcome.blocks_promotion() {
            if let Some(entry) = state
                .deps
                .protocol
                .connection_registry
                .entry_if_owner(&target.resource, &target.owner)
            {
                entry.reset_offline_flush();
            }
        }
        if outcome.claimed > 0 {
            debug!(
                recipient = %recipient,
                resource = %target.resource,
                claimed = outcome.claimed,
                pushed = outcome.pushed,
                deferred_transient = outcome.deferred_transient,
                "terminal cleanup re-drove pending_delivery rows onto a live resource"
            );
        }
        if retry_handoff && !cancel.is_cancelled() {
            spawn_terminal_pending_ordering_retry(
                state,
                target,
                outcome,
                retry_lease,
                cancel.clone(),
            );
        }
        if target_still_current {
            return last_outcome;
        }
    }
    last_outcome
}

fn spawn_terminal_pending_ordering_retry(
    state: &WebSocketState,
    mut target: LivePendingFlushTarget,
    mut outcome: FlushOutcome,
    retry_lease: waddle_xmpp::registry::TerminalOrderingRetryLease,
    cancel: tokio_util::sync::CancellationToken,
) {
    let storage = state.deps.protocol.pending_delivery_storage.clone();
    let registry = state.deps.protocol.connection_registry.clone();
    let blocking = state.deps.protocol.blocking_storage.clone();
    let ingress = state.deps.protocol.ingress.clone();
    let mam_storage = state.deps.protocol.mam_storage.clone();
    let recipient = target.resource.to_bare();
    // The recipient's own tenant stamps the messages it is handed.
    let domain = state.tenant_of(&recipient).domain().to_owned();
    tokio::spawn(async move {
        let mut retry_lease = retry_lease;
        let resolver = MamArchiveResolver { mam_storage };
        // Release settlement is independent of resource ownership. Afterwards,
        // allow one fresh target selection: its initial presence may already
        // have run while the old claim was still waiting for storage recovery.
        for _ in 0..2 {
            outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                resumed = crate::pending_delivery::resume_flush_for_resource_with_retry(
                    &storage,
                    &registry,
                    &recipient,
                    &target.resource,
                    crate::pending_delivery::FlushContext {
                        server_domain: &domain,
                        sm_session: target.sm_session.as_ref(),
                        blocking_storage: Some(&blocking),
                        owner: Some(&target.owner),
                        archive_resolver: &resolver,
                        dispatch_gate: Some(ingress.as_ref()),
                    },
                    outcome,
                ) => resumed,
            };
            if cancel.is_cancelled() {
                return;
            }
            if let Some(entry) = registry.entry_if_owner(&target.resource, &target.owner) {
                if entry.is_locally_hosted()
                    && entry.is_presence_available()
                    && entry.presence_priority() >= 0
                {
                    if outcome.deferred_transient > 0 {
                        entry.reset_offline_flush();
                    }
                    return;
                }
            }
            // Old claim/offer work has settled before releasing its gate.
            // A successor owns a distinct gate and may already have its own pump.
            drop(retry_lease);
            let Some(replacement) = preferred_live_pending_flush_target(&registry, &recipient)
            else {
                return;
            };
            let Some(entry) = registry.entry_if_owner(&replacement.resource, &replacement.owner)
            else {
                return;
            };
            let Some(replacement_lease) = entry.try_acquire_terminal_ordering_retry() else {
                return;
            };
            retry_lease = replacement_lease;
            target = replacement;
            outcome = FlushOutcome::default();
        }
    });
}

/// Terminal reflush must re-open the replacement session's once-only offline
/// flush gate whenever retryable rows remain unclaimed. This catches not only
/// transient archive failures (`deferred_transient > 0`) but also early aborts
/// before a row is ever claimed (e.g. blocklist/claim-storage failures), which
/// otherwise leave a live replacement with a spent CAS and no janitor that can
/// flush the bare-JID backlog.
async fn terminal_reflush_outcome(
    state: &WebSocketState,
    recipient: &BareJid,
) -> TerminalRedriveOutcome {
    match state
        .deps
        .protocol
        .pending_delivery_storage
        .list(recipient)
        .await
    {
        // Claimed but unsequenced rows can still belong to a failed-release
        // worker. A second terminal pass must not promote its later tail ahead
        // of those rows merely because it could not claim them itself.
        Ok(rows) => {
            if rows.iter().any(|row| row.flushed_in_session.is_none()) {
                TerminalRedriveOutcome::Aborted
            } else if rows.iter().any(|row| row.outbound_sequence.is_none()) {
                TerminalRedriveOutcome::OrderingDeferred
            } else {
                TerminalRedriveOutcome::Settled
            }
        }
        Err(error) => {
            warn!(
                recipient = %recipient,
                error = %error,
                "terminal cleanup could not inspect pending_delivery after live reflush; rearming replacement flush conservatively"
            );
            TerminalRedriveOutcome::Aborted
        }
    }
}

/// Build the detached payload needed solely for terminal recovery when the
/// connection registry slot may already belong to a same-JID replacement.
/// These fields are never made resumable: promotion uses the typed JID and
/// unacked queue, while the replacement retains all registry/MUC ownership.
fn terminal_recovery_snapshot(
    jid: &FullJid,
    conn: &WsConnState,
) -> waddle_xmpp::stream_management::DetachedSessionSnapshot {
    waddle_xmpp::stream_management::DetachedSessionSnapshot {
        user_id: conn
            .authenticated_session
            .as_ref()
            .map(|session| session.user_jid.to_string())
            .unwrap_or_else(|| jid.to_bare().to_string()),
        jid: jid.clone(),
        occupancy_session: conn.occupancy_session,
        carbons_enabled: conn.carbons_enabled,
        roster_interested: conn.roster_interested,
        blocklist_interested: conn.blocklist_interested,
        presence_available: conn.presence_available,
        presence_show: conn.presence_show.clone(),
        presence_status: conn.presence_status.clone(),
        presence_priority: conn.presence_priority,
        presence_payloads: conn.presence_payloads.clone(),
        pending_subscribes_flushed: conn.pending_subscribes_flushed,
    }
}

/// Combine replies recorded after cap exhaustion with the accepted outbound
/// receiver backlog into one synthetic detached session. Both buffers are
/// promoted rather than made resumable; terminal recovery itself is bounded,
/// keeping the recorded prefix and dropping later replayable stanzas once the
/// terminal cap is full. Keeping one session per stream preserves the
/// promotion helper's retry identity invariant.
async fn terminal_recovery_session<'a>(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    conn: &mut WsConnState,
    mut custody: PromotionSessionGuard<'a>,
    can_promote_incrementally: bool,
) -> TerminalRecoverySessionResult<'a> {
    outbound_rx.close();
    conn.ensure_terminal_sm_recovery();
    let inventory_ready = custody.inventory_registered();
    let detached = custody.session_mut();
    let blocklist = match super::replay::load_terminal_recovery_blocklist(
        state,
        &detached.jid.to_bare(),
    )
    .await
    {
        Ok(blocklist) => Some(blocklist),
        Err(error) => {
            warn!(
                stream_id = %detached.stream_id,
                jid = %detached.jid,
                %error,
                "terminal recovery could not load blocklist; retaining terminal overflow for retry"
            );
            None
        }
    };
    let recent_tombstones = crate::sm_promotion::recent_tombstones_for_promotion(
        &state.deps.protocol.sm_session_registry,
        "terminal recovery overflow promotion",
    )
    .unwrap_or_default();
    // Preserve offline FIFO ordering: the live/unacked prefix must reach its
    // Q6 sink before any subsequently accepted channel frame. Once that
    // prefix is settled, channel work is promoted one frame at a time rather
    // than being allowed to grow another terminal replay queue.
    let (promote_incrementally, mut queued_pending_rows, prefix_redrive_aborted) = match (
        can_promote_incrementally && inventory_ready,
        blocklist.as_ref(),
    ) {
        (false, _) => (false, false, false),
        (true, Some(blocklist)) => {
            let prefix =
                promote_terminal_recovery_prefix(state, detached, blocklist, &recent_tombstones)
                    .await;
            (prefix.settled, prefix.queued_rows, prefix.redrive_aborted)
        }
        (true, None) => (false, false, false),
    };
    // Per-item re-drives inside the prefix promotion already covered freshly
    // queued rows (and halted the prefix on an aborted re-drive, which also
    // clears `promote_incrementally` via `settled`).
    let drain_outcome = drain_outbound_into_terminal_recovery(
        state,
        conn,
        outbound_rx,
        PendingRowDrainPolicy::ReleaseForTerminalRecovery,
        TerminalDrainContext {
            session: detached,
            blocklist: blocklist.as_ref(),
            recent_tombstones: &recent_tombstones,
            promote_incrementally,
            inventory_ready,
        },
    )
    .await;
    detached.outbound_count = drain_outcome.outbound_count;
    queued_pending_rows |= drain_outcome.queued_pending_rows;
    TerminalRecoverySessionResult {
        custody,
        released_pending_rows: drain_outcome.released_pending_rows,
        queued_pending_rows,
        release_failed_pending_rows: drain_outcome.release_failed_pending_rows,
        prefix_redrive_aborted: prefix_redrive_aborted || drain_outcome.redrive_aborted,
    }
}

/// Persist a synthetic terminal-recovery entry into the stream's durable
/// `sm_unacked` rows. Retry retention goes through
/// `reinsert_for_retry`, whose reconciliation keeps only sequences present
/// durably whenever the durable session row exists — without this write an
/// ownership/blocklist/storage failure would silently drop exactly the
/// terminal backlog and accepted channel tail before the janitor's retry.
pub(super) async fn persist_terminal_suffix_entry(
    state: &WebSocketState,
    capture: &mut waddle_xmpp::stream_management::DetachedSession,
    stanza: &waddle_xmpp::stream_management::DetachedUnackedStanza,
) -> Option<waddle_xmpp::stream_management::persistence::PromotionAppendOutcome> {
    let stream_id = &capture.stream_id;
    match state
        .deps
        .protocol
        .sm_session_registry
        .append_promotion_stanza(capture, stanza)
        .await
    {
        Ok(outcome) => {
            if outcome
                == waddle_xmpp::stream_management::persistence::PromotionAppendOutcome::Retired
            {
                capture
                    .unacked_stanzas
                    .retain(|entry| entry.sequence != stanza.sequence);
            }
            Some(outcome)
        }
        Err(error) => {
            warn!(%stream_id, sequence = stanza.sequence, %error,
                "terminal recovery could not persist its suffix; retaining for retry");
            None
        }
    }
}

fn capture_terminal_recovery_backlog(
    conn: &mut WsConnState,
    detached: &mut waddle_xmpp::stream_management::DetachedSession,
    detached_snapshot: waddle_xmpp::stream_management::DetachedSessionSnapshot,
) {
    if let Some(backlog) = conn
        .terminal_sm_recovery
        .to_detached_session(detached_snapshot)
    {
        let watermark = detached.outbound_count;
        for (offset, mut stanza) in backlog.unacked_stanzas.into_iter().enumerate() {
            stanza.sequence = watermark.wrapping_add(u32::try_from(offset + 1).unwrap_or(u32::MAX));
            detached.outbound_count = stanza.sequence;
            detached.unacked_stanzas.push(stanza);
        }
    }
}

struct TerminalPrefixPromotion {
    /// The prefix settled completely; overflow may promote incrementally.
    settled: bool,
    /// The prefix inserted fresh `pending_delivery` rows whose
    /// online-resource snapshot may have missed a replacement binding
    /// concurrently — the caller must re-drive them before promoting
    /// later traffic.
    queued_rows: bool,
    /// A queued row's re-drive aborted mid-prefix: the retained remainder
    /// must not be promoted at all (not even by the final displaced
    /// promotion) until the stuck row settles via the janitor.
    redrive_aborted: bool,
}

/// Promote the recorded prefix ONE entry at a time, stopping at the first
/// storage failure so every later entry stays queued BEHIND the failed one —
/// batch promotion retained only the failed entry, and the queued-row
/// re-drive then delivered a later success before the retry could re-promote
/// the earlier failure, inverting the stream's accepted FIFO order. Per-item
/// promotion also re-checks tombstones per entry and re-drives each freshly
/// queued row before the next entry can be delivered live, mirroring the
/// overflow drain's contract.
async fn promote_terminal_recovery_prefix(
    state: &WebSocketState,
    detached: &mut waddle_xmpp::stream_management::DetachedSession,
    _blocklist: &waddle_xmpp::protocol::session_state::Blocklist,
    recent_tombstones: &[waddle_xmpp::stream_management::RecentTombstoneRecord],
) -> TerminalPrefixPromotion {
    let recipient_tenant = state.tenant_of(&detached.jid.to_bare());
    if detached.unacked_stanzas.is_empty() {
        return TerminalPrefixPromotion {
            settled: true,
            queued_rows: false,
            redrive_aborted: false,
        };
    }
    // The sole outer guard keeps every unstarted entry through backend awaits.
    // Remove a prefix entry only once its canonical source row is retired.
    let entries = detached.unacked_stanzas.clone();
    let mut queued_rows = false;
    let mut halted = false;
    let mut redrive_aborted = false;
    for entry in entries {
        if halted {
            break;
        }
        let blocklist =
            match super::replay::load_terminal_recovery_blocklist(state, &detached.jid.to_bare())
                .await
            {
                Ok(blocklist) => blocklist,
                Err(error) => {
                    warn!(
                        stream_id = %detached.stream_id,
                        jid = %detached.jid,
                        %error,
                        "terminal recovery prefix could not refresh blocklist; retaining the \
                         remaining prefix for retry"
                    );
                    halted = true;
                    continue;
                }
            };
        let item_tombstones = crate::sm_promotion::recent_tombstones_for_promotion(
            &state.deps.protocol.sm_session_registry,
            "terminal recovery prefix promotion",
        )
        .unwrap_or_else(|_| recent_tombstones.to_vec());
        let summary = crate::sm_promotion::promote_terminal_overflow_entry(
            detached,
            entry.clone(),
            TerminalOverflowPromotionDeps {
                sm_registry: &state.deps.protocol.sm_session_registry,
                registry: &state.deps.protocol.connection_registry,
                user_registry: &state.deps.protocol.user_registry,
                pending_storage: &state.deps.protocol.pending_delivery_storage,
                blocklist: &blocklist,
                server_domain: recipient_tenant.domain(),
                recent_tombstones: &item_tombstones,
                allow_unfenced_effects: true,
            },
        )
        .await;
        if !summary.has_storage_failure() {
            detached
                .unacked_stanzas
                .retain(|queued| queued.sequence != entry.sequence);
        }
        crate::sm_promotion::scrub_pending_for_tombstones_recorded_during_promotion(
            &state.deps.protocol.sm_session_registry,
            &state.deps.protocol.pending_delivery_storage,
            &item_tombstones,
            "terminal recovery prefix promotion",
        )
        .await;
        if summary.has_storage_failure() {
            halted = true;
            continue;
        }
        if summary.queued > 0 {
            queued_rows = true;
            if redrive_terminal_pending_rows_to_live_resource(state, &detached.jid.to_bare())
                .await
                .blocks_promotion()
            {
                // The queued row could not reach the live target; promoting
                // later entries directly would overtake it — including via
                // the final displaced promotion, so the abort propagates.
                halted = true;
                redrive_aborted = true;
            }
        }
    }
    TerminalPrefixPromotion {
        settled: !halted && detached.unacked_stanzas.is_empty(),
        queued_rows,
        redrive_aborted,
    }
}

fn force_detach_requires_actor_unregister(
    origin: waddle_xmpp::registry::ForceDetachOrigin,
) -> bool {
    origin == waddle_xmpp::registry::ForceDetachOrigin::CrossNodeResume || origin.is_terminal()
}

#[cfg(test)]
mod force_detach_tests {
    use super::*;

    #[test]
    fn only_cross_node_resume_reenters_the_registry() {
        assert!(!force_detach_requires_actor_unregister(
            waddle_xmpp::registry::ForceDetachOrigin::RegistryStaleActorRetirement
        ));
        assert!(!force_detach_requires_actor_unregister(
            waddle_xmpp::registry::ForceDetachOrigin::OwnerManagedRetirement
        ));
        assert!(force_detach_requires_actor_unregister(
            waddle_xmpp::registry::ForceDetachOrigin::CrossNodeResume
        ));
        // A retirement's cleanup removes the actor entry itself, as a
        // replacing bind's does.
        assert!(force_detach_requires_actor_unregister(
            waddle_xmpp::registry::ForceDetachOrigin::AccountRetirement
        ));
    }
}

/// A session that enabled resumable SM but cannot prove a durable resume
/// identity (pre-v11 row, or no authenticated session) still owns two
/// things that must not vanish with it: the `<enabled/>` path published a
/// durable ClaimStore claim for its stream id, and `to_detached_session`
/// already captured its unacked server stanzas. Move the claim into
/// terminal-release inventory and run the captured queues through the
/// XEP-0198 §5 promote → confirm chain before falling back to ordinary
/// non-resumable cleanup.
async fn refuse_detach_without_principal(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    jid: &FullJid,
    conn: &mut WsConnState,
    mut detached_sessions: Vec<PromotionSessionGuard<'_>>,
    row_recovery: TerminalRowRecovery,
    terminal_route_removal: TerminalRouteRemoval,
) -> ConnectionShutdownOutcome {
    let account_tenant = state.tenant_of(&jid.to_bare());
    let mut inventory_failed = false;
    for custody in &mut detached_sessions {
        if let Err(error) = custody.register_inventory().await {
            warn!(stream_id = %custody.session().stream_id, %error,
                "terminal detach could not register promotion inventory; retaining source");
            inventory_failed = true;
        }
    }
    if !inventory_failed {
        let _ = forget_terminal_ingress_stream_and_wait(state, &conn.sm_state).await;
    }
    // A terminal session must disappear from the exact-FullJID routing table
    // before promotion. Otherwise `send_to` can successfully target this
    // closed channel and drop a <no-store/> stanza instead of taking the
    // pending-delivery fallback. Owner gating leaves a replacement untouched.
    let terminal_removed = match terminal_route_removal {
        TerminalRouteRemoval::NotAttempted => conn.registry_owner.as_ref().and_then(|owner| {
            conn.sm_recovery_required.then(|| {
                withdraw_binding(state, jid, owner)
                    .map(|entry| (entry.is_presence_available(), *owner))
            })?
        }),
        TerminalRouteRemoval::Attempted(removed) => removed,
    };
    let pre_promotion_redrive_aborted = if row_recovery.released_rows {
        // Preserve FIFO when terminal recovery released an earlier
        // pending_delivery row but still has later unacked traffic to
        // promote: drive the released prefix back onto any live replacement
        // before promotion can enqueue the tail. An abort means the earlier
        // row is still pending at a live replacement — promoting the tail
        // now would overtake it, so the session defers to the janitor.
        redrive_terminal_pending_rows_to_live_resource(state, &jid.to_bare())
            .await
            .blocks_promotion()
    } else {
        false
    };
    // Keep this stream's claim live throughout every promotion. The claim
    // janitor uses SM liveness/fences, and deferring it before the locally
    // held batch is registered would let a sweep release the fence midway.
    let (retrying, promotion_queued_rows) = if detached_sessions.is_empty() {
        (false, false)
    } else if inventory_failed
        || row_recovery.ownership_unknown
        || row_recovery.redrive_aborted
        || pre_promotion_redrive_aborted
    {
        // Two deferral reasons share this arm: row ownership could not be
        // discovered (promoting could duplicate still-claimed durable rows),
        // or an earlier released row is stuck at a live replacement
        // (promoting the tail would overtake it). Keep the whole queue out
        // of promotion and hand it to the SM-expiry janitor, whose retry
        // pass re-runs discovery and the re-drive before promoting.
        let mut conn_stream_retrying = false;
        for mut retry_guard in detached_sessions {
            let session = retry_guard.session().clone();
            let is_conn_stream = conn
                .sm_state
                .stream_id
                .as_deref()
                .is_some_and(|stream_id| stream_id == session.stream_id);
            let retained = if crate::sm_promotion::reinsert_failed_session_for_retry(
                &state.deps.protocol.sm_session_registry,
                session,
            )
            .await
            {
                retry_guard.complete();
                true
            } else {
                retry_guard.retain_for_retry()
            };
            conn_stream_retrying |= retained && is_conn_stream;
        }
        (conn_stream_retrying, false)
    } else {
        let outcome = crate::sm_promotion::promote_guarded_sessions(
            detached_sessions,
            DisplacedPromotionDeps {
                sm_registry: &state.deps.protocol.sm_session_registry,
                connection_registry: &state.deps.protocol.connection_registry,
                user_registry: &state.deps.protocol.user_registry,
                pending_storage: &state.deps.protocol.pending_delivery_storage,
                blocking_storage: state.deps.protocol.blocking_storage.as_ref(),
                server_domain: account_tenant.domain(),
            },
        )
        .await;
        for completed in outcome.completed_stream_ids() {
            retire_ingress_stream(
                state,
                &waddle_xmpp::pending_delivery::SmSessionId::new(completed),
            )
            .await;
        }
        (
            conn.sm_state
                .stream_id
                .as_deref()
                .is_some_and(|stream_id| outcome.is_retrying(stream_id)),
            outcome.queued_pending_rows(),
        )
    };
    if row_recovery.queued_pending_rows || promotion_queued_rows {
        // Rows promotion freshly queued while a replacement bound mid-await
        // (spending its once-only offline flush) are already durable and are
        // NOT re-reported by a promotion retry — re-drive them regardless of
        // retry status, before a later retry can deliver the remaining tail
        // ahead of them.
        redrive_terminal_pending_rows_to_live_resource(state, &jid.to_bare()).await;
    }
    if !retrying {
        super::stream_management::defer_superseded_sm_claim(state, &conn.sm_state);
        if row_recovery.release_failed_known_rows {
            // Known row-backed replay copies were stripped while their
            // release failed; the settled promotion's `release_claim` has
            // since freed those rows and nothing else re-drives them.
            redrive_terminal_pending_rows_to_live_resource(state, &jid.to_bare()).await;
        }
    }
    conn.sm_ingress_fence = None;
    conn.sm_state.reset();
    if let Some((was_presence_available, owner)) = terminal_removed {
        // The promotion await above can overlap a same-FullJID replacement
        // binding and rejoining rooms. At this point the old route is already
        // gone, so any live registry entry is necessarily that replacement and
        // owns the FullJID-keyed resources below.
        let replacement_took_over = state.deps.protocol.connection_registry.entry(jid).is_some();
        // The MUC sweep is generation-scoped (#1703) and therefore runs even
        // when a replacement retook the FullJID: rooms the replacement
        // re-joined answer `Superseded`, rooms it did not re-join are only
        // this session's to converge. The other FullJID-keyed resources stay
        // owner-gated below.
        let cleanup_origin = clustered_cleanup_origin(state, jid, &owner).await;
        cleanup_muc_presence_with_origin(
            state,
            jid,
            LeaveSessionSelector::Generation(conn.occupancy_session),
            cleanup_origin.as_ref(),
            LocalSweep {
                remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                recording: SweepFailureRecording::RecordSweep,
                scope: LocalRoomSweepScope::EveryRoom,
                removal: MucRemovalCause::Voluntary,
            },
        )
        .await;
        if !replacement_took_over {
            state.deps.protocol.caps_resolver.drop_resource(jid);
            retire_remote_binding(state, jid, &owner).await;
        } else {
            debug!(
                jid = %jid,
                "Skipped terminal shared-resource cleanup: a replacement connection retook the FullJid during promotion"
            );
        }
        // Replacement ownership protects FullJID-scoped teardown, but does
        // not mean that the replacement has advertised presence. The helper
        // performs the required presence-aware suppression check.
        broadcast_unavailable_if_no_replacement(state, jid, was_presence_available).await;
        retire_binding(state, jid, &owner).await;
        outbound_rx.close();
        return ConnectionShutdownOutcome::NotPersisted;
    }
    conn.sm_recovery_required = false;
    cleanup_without_resumable_snapshot(state, outbound_rx, jid, conn).await
}

async fn cleanup_without_resumable_snapshot(
    state: &WebSocketState,
    outbound_rx: &mut mpsc::Receiver<OutboundStanza>,
    jid: &FullJid,
    conn: &mut WsConnState,
) -> ConnectionShutdownOutcome {
    conn.phase = ConnectionPhase::closing(Some(jid.clone()));
    Box::pin(cleanup_connection_shutdown(state, outbound_rx, conn, false)).await
}

/// XEP-0045 §7.14 for remote rooms: a resource whose session ended for
/// good leaves every remote room it joined through the S2S route. Every
/// caller of [`broadcast_unavailable_if_no_replacement`] has already removed
/// its own registry entry, so an entry for the full JID now is a
/// replacement's. A replacement holds the same full JID, which is all a
/// remote room knows of its occupant, so its rooms are left to it: leaving
/// them here could reach the room after the replacement's own join and
/// remove it.
async fn leave_remote_rooms_if_no_replacement(state: &WebSocketState, jid: &FullJid) {
    leave_remote_rooms_unless_replaced(state, jid, None).await;
}

/// [`leave_remote_rooms_if_no_replacement`] for a caller whose own binding
/// `own` may still be published: an entry under that binding is the ended
/// session's, not a replacement's.
async fn leave_remote_rooms_unless_replaced(
    state: &WebSocketState,
    jid: &FullJid,
    own: Option<&waddle_xmpp::registry::LocalConnectionBindingId>,
) {
    let replaced = state
        .deps
        .protocol
        .connection_registry
        .entry(jid)
        .is_some_and(|entry| own.is_none_or(|own| entry.binding_id() != *own));
    if !replaced {
        state.deps.remote_route.resource_ended(jid).await;
    }
}

/// RFC 6121 §4.5.2: an ungraceful session end (connection drop with no
/// self-sent unavailable) requires the SERVER to broadcast `<presence
/// type='unavailable'/>` from this full JID to the user's presence
/// subscribers (#1105).
///
/// Gated twice. `was_presence_available` comes from the entry the caller
/// just owned and removed — a bound-but-silent resource advertised
/// nothing, so there is nothing to retract. And a fresh registry lookup
/// must find no PRESENCE-AVAILABLE replacement for this full JID: the
/// owner-gated unregister only protects the map slot, not ordering
/// against a replacement's presence — broadcasting after the newcomer's
/// available would leave subscribers on a stale unavailable for a JID
/// that is online (round-2 concurrency review). A replacement that is
/// merely REGISTERED has broadcast nothing yet, so suppression would be
/// wrong there: if it never sends presence, subscribers keep the
/// dropped session's stale available forever. Broadcasting is correct
/// in every interleaving of that case — the replacement's future
/// available lands after our unavailable and wins (round-3 review).
pub(crate) async fn broadcast_unavailable_if_no_replacement(
    state: &WebSocketState,
    jid: &FullJid,
    was_presence_available: bool,
) -> handlers::presence::TerminatedPresenceBroadcastOutcome {
    leave_remote_rooms_if_no_replacement(state, jid).await;
    if !was_presence_available {
        return handlers::presence::TerminatedPresenceBroadcastOutcome::Completed;
    }
    if state
        .deps
        .protocol
        .connection_registry
        .entry(jid)
        .is_some_and(|entry| entry.is_presence_available())
    {
        debug!(
            jid = %jid,
            "Suppressed terminated-session unavailable: an available replacement connection is live"
        );
        return handlers::presence::TerminatedPresenceBroadcastOutcome::Completed;
    }
    handlers::presence::broadcast_unavailable_for_terminated_session(state, jid).await
}

async fn cleanup_muc_presence(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    removal: MucRemovalCause,
) -> bool {
    cleanup_muc_presence_with_origin(
        state,
        jid,
        session,
        None,
        LocalSweep {
            remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
            attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
            recording: SweepFailureRecording::RecordSweep,
            scope: LocalRoomSweepScope::EveryRoom,
            removal,
        },
    )
    .await
}

/// Which local rooms a cleanup pass sweeps with its `LeaveByRealJid` loop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalRoomSweepScope {
    /// A connection's own cleanup: every local room, with the connection's
    /// selector (its occupancy generation).
    EveryRoom,
    /// The remote-membership janitor's redrive: no connection is behind it,
    /// so only rooms backed by a retained membership snapshot are swept, each
    /// with the generation that snapshot recorded. Any other local room this
    /// full JID occupies belongs to a live (possibly cross-node) session and
    /// is never that redrive's responsibility. The filter selects only
    /// snapshots whose exact generation was proven non-resumable.
    #[cfg(feature = "clustering")]
    MembershipBacked {
        generation: MembershipGenerationFilter,
    },
}

/// Whether an enumeration/lookup failure records a `FullJidSweep`. The
/// janitor's redrive passes `JanitorRequeues`: it already holds the drained
/// sweep and requeues it WITH BACKOFF on failure — re-recording from inside
/// the redrive would merge an immediate deadline over that backoff and spin
/// the sweep on every janitor tick during a registry outage (#1647).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SweepFailureRecording {
    /// A fresh cleanup pass: mint the remote-membership ceiling now and
    /// record a `FullJidSweep` carrying it on enumeration/lookup failure.
    RecordSweep,
    /// The janitor's redrive of a retained sweep: reuse the ORIGINAL pass's
    /// remote ceiling and let the janitor requeue on failure.
    JanitorRequeues { remote_ceiling: u64 },
}

fn retain_remote_membership_departure(
    state: &WebSocketState,
    room: BareJid,
    jid: &FullJid,
    occupant_session: waddle_xmpp_core::OccupancySessionGeneration,
    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId,
    removal: MucRemovalCause,
) {
    state
        .deps
        .protocol
        .pending_local_muc_departures
        .record(LocalDepartureItem::RoomDeparture {
            room,
            jid: jid.clone(),
            cause: OccupancyLeaveCause::Disconnect,
            selector: LeaveSessionSelector::Generation(occupant_session),
            attempt,
            notified: HashSet::new(),
            removal,
        });
}

/// Explicit replacement may re-drive its exact generation immediately after
/// connectivity recovers. Routine shutdown and janitors retain their backoff.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteCleanupRetryPolicy {
    RespectBackoff,
    ImmediateExactGeneration,
}

/// Everything one full-JID leave sweep needs beyond "which JID, which
/// session": its occupancy-order fence, what it does with a failure, which
/// local rooms it covers, and what the §7.14 broadcast says about WHY.
#[derive(Clone, Copy)]
struct LocalSweep {
    remote_retry: RemoteCleanupRetryPolicy,
    /// The occupancy-order ceiling shared by every room in this pass.
    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId,
    recording: SweepFailureRecording,
    scope: LocalRoomSweepScope,
    removal: MucRemovalCause,
}

async fn cleanup_muc_presence_with_origin(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    origin: Option<&OrderedRelayRouteOrigin>,
    sweep: LocalSweep,
) -> bool {
    cleanup_muc_presence_in(state, jid, session, origin, sweep, None).await
}

/// [`cleanup_muc_presence_with_origin`], sweeping `only` that room when one
/// is named instead of every room this process holds.
async fn cleanup_muc_presence_in(
    state: &WebSocketState,
    jid: &FullJid,
    session: LeaveSessionSelector,
    origin: Option<&OrderedRelayRouteOrigin>,
    sweep: LocalSweep,
    only: Option<&BareJid>,
) -> bool {
    let LocalSweep {
        remote_retry,
        attempt: sweep_attempt,
        recording: sweep_recording,
        scope: sweep_scope,
        removal,
    } = sweep;
    let remote_ceiling = match sweep_recording {
        SweepFailureRecording::RecordSweep => state
            .deps
            .protocol
            .remote_muc_memberships
            .generation_watermark(),
        SweepFailureRecording::JanitorRequeues { remote_ceiling } => remote_ceiling,
    };
    // A connection-scoped sweep (`Generation`) only ever acts on memberships
    // ITS join recorded; a replacement's snapshot recorded in the meantime
    // stays for the replacement's own cleanup (#1703).
    let connection_generation = match (session, sweep_scope) {
        (LeaveSessionSelector::Generation(generation), LocalRoomSweepScope::EveryRoom) => {
            MembershipGenerationFilter::Only(generation)
        }
        #[cfg(feature = "clustering")]
        (_, LocalRoomSweepScope::MembershipBacked { generation }) => generation,
        (LeaveSessionSelector::Any | LeaveSessionSelector::JoinedAtOrBefore(_), _) => {
            MembershipGenerationFilter::Any
        }
    };
    let remote_membership_sessions = state
        .deps
        .protocol
        .remote_muc_memberships
        .occupancy_sessions_for_occupant_below(jid, remote_ceiling, connection_generation);
    // Refused SM detach can re-enter shutdown once. Keep the remote relay
    // future out of the enclosing shutdown future so that bounded re-entry
    // also fits the default debug-test stack. Single-room sweeps target only
    // that local room and must not tear down unrelated remote memberships.
    let mut completed = if only.is_some() {
        true
    } else {
        Box::pin(cleanup_remote_muc_presence(
            state,
            jid,
            origin,
            remote_ceiling,
            connection_generation,
            remote_retry,
        ))
        .await
    };

    let listed = match only {
        Some(room) => Ok(vec![room.clone()]),
        None => {
            RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                .list_rooms()
                .await
        }
    };
    let room_jids = match listed {
        Ok(room_jids) => room_jids,
        Err(error) => {
            completed = false;
            warn!(error = %error, "Failed to list room actors");
            for (room, occupant_session) in &remote_membership_sessions {
                retain_remote_membership_departure(
                    state,
                    room.clone(),
                    jid,
                    *occupant_session,
                    sweep_attempt,
                    removal,
                );
            }
            if sweep_recording == SweepFailureRecording::RecordSweep {
                state.deps.protocol.pending_local_muc_departures.record(
                    LocalDepartureItem::FullJidSweep {
                        jid: jid.clone(),
                        selector: session,
                        attempt: sweep_attempt,
                        remote_ceiling,
                        removal,
                    },
                );
            }
            Vec::new()
        }
    };
    for room_jid in room_jids {
        let session = match remote_membership_sessions.get(&room_jid) {
            Some(occupant_session) if only.is_none() => {
                LeaveSessionSelector::Generation(*occupant_session)
            }
            #[cfg(feature = "clustering")]
            None if matches!(sweep_scope, LocalRoomSweepScope::MembershipBacked { .. }) => continue,
            _ => session,
        };
        let room_actor = match get_room_actor_result(state, &room_jid).await {
            Ok(Some(room_actor)) => room_actor,
            Ok(None) => continue,
            Err(error) => {
                completed = false;
                warn!(room = %room_jid, error = %error, "Failed to get room actor");
                if only.is_some() {
                    if sweep_recording == SweepFailureRecording::RecordSweep {
                        state.deps.protocol.pending_local_muc_departures.record(
                            LocalDepartureItem::RoomDeparture {
                                room: room_jid.clone(),
                                jid: jid.clone(),
                                cause: OccupancyLeaveCause::Disconnect,
                                selector: session,
                                attempt: sweep_attempt,
                                notified: HashSet::new(),
                                removal,
                            },
                        );
                    }
                } else if let Some(occupant_session) = remote_membership_sessions.get(&room_jid) {
                    retain_remote_membership_departure(
                        state,
                        room_jid.clone(),
                        jid,
                        *occupant_session,
                        sweep_attempt,
                        removal,
                    );
                } else if sweep_recording == SweepFailureRecording::RecordSweep {
                    state.deps.protocol.pending_local_muc_departures.record(
                        LocalDepartureItem::FullJidSweep {
                            jid: jid.clone(),
                            selector: session,
                            attempt: sweep_attempt,
                            remote_ceiling,
                            removal,
                        },
                    );
                }
                continue;
            }
        };
        // Bounded: one wedged room (stuck projection transaction or mailbox)
        // must not stall the sweep of every other room this JID occupies.
        // Every room shares the sweep's attempt: it was minted when THIS
        // cleanup pass (or the original one, on a redrive) started, so a
        // session that (re)joined since is `Superseded` by the order fence.
        let attempt = sweep_attempt;
        let in_flight = LocalDepartureItem::InFlight {
            room: room_jid.clone(),
            jid: jid.clone(),
            cause: OccupancyLeaveCause::Disconnect,
            selector: session,
            attempt,
            notified: HashSet::new(),
            removal,
        };
        state
            .deps
            .protocol
            .pending_local_muc_departures
            .record_in_flight(in_flight.clone());
        let _in_flight_lease = InFlightLease::hold(
            Arc::clone(&state.deps.protocol.pending_local_muc_departures),
            in_flight.clone(),
        );
        let leave_result = ask_leave_bounded(
            &room_actor,
            LeaveByRealJid {
                sender_jid: jid.clone(),
                cause: OccupancyLeaveCause::Disconnect,
                session,
                attempt,
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            },
        )
        .await;
        // SFU teardown runs *after* the room actor has dropped the
        // session so the MUC's view of the world is the leading edge
        // (the membership gate immediately reports the user as a
        // non-occupant) and the SFU's view is the trailing edge —
        // matches `handle_muc_leave`'s "XMPP says they left, then
        // notify SFU" semantics. Tab close / SM-expiry: the client
        // never sends a graceful `request-leave` on
        // `urn:waddle:muc-call:0`, so without this call the SFU
        // would otherwise hold the participant slot until its own
        // (long) timeout. Idempotent on the SFU side — calling for
        // rooms where the user was never in a call is a no-op.
        // SFU teardown is keyed by (room, full JID) and idempotent: the
        // connection is physically gone, so it runs on the first attempt
        // regardless of how the room answered (today's semantics; #1703 tracks
        // the generation-safe variant).
        // An unbound (webhook-restored) SFU registration is torn down only
        // when the room confirmed this session's departure; on
        // `Superseded`/`NotOccupant`/failure it may be a restored live
        // replacement and is kept (#1703).
        // Only a FRESH pass counts as evidence: the janitor's redrive reuses
        // the original attempt and can replay a retained receipt (an owed
        // old-nick departure) while the full JID is live again under another
        // nick.
        let unbound_policy = match (&leave_result, sweep_recording) {
            (
                Ok(LeaveDisposition::Left(_) | LeaveDisposition::Suppressed { .. }),
                SweepFailureRecording::RecordSweep,
            ) => waddle_sfu::UnboundOccupantPolicy::TearDown,
            _ => waddle_sfu::UnboundOccupantPolicy::Keep,
        };
        match session {
            LeaveSessionSelector::Generation(occupant) => {
                let _ = super::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                    state,
                    &room_jid,
                    jid,
                    occupant,
                    unbound_policy,
                    None,
                );
            }
            LeaveSessionSelector::Any | LeaveSessionSelector::JoinedAtOrBefore(_) => {
                super::muc_call_sfu::unregister_participant_from_room_ungated(
                    state, &room_jid, jid,
                );
            }
        }
        match leave_result {
            Ok(LeaveDisposition::Left(outcome)) => {
                debug!(
                    room = %room_jid,
                    nick = %outcome.nick,
                    removed_last_session = outcome.removed_last_session,
                    "Removed user from MUC room on disconnect"
                );
                // Tell remaining occupants the user is gone. Without
                // this fan-out, a tab-close / SM-expiry / panic-shed
                // disconnect on a participant who had advertised the
                // `<call xmlns='urn:waddle:muc-call:0'/>` extension
                // leaves the "N in call" chip lit on every other
                // occupant's client. The explicit-leave path
                // (`handle_muc_leave`) calls the same helper, so the
                // wire shape is identical regardless of how the
                // session ended.
                let leave_fanout = broadcast_muc_leave_to_remaining_resumable(
                    state,
                    &room_jid,
                    jid,
                    &outcome,
                    removal,
                    Some(LeaveFanOutProgress {
                        skip: &NO_SKIP,
                        record: Some((
                            &state.deps.protocol.pending_local_muc_departures,
                            &in_flight,
                        )),
                    }),
                )
                .await;
                let muji_fanout = if removal.is_announced() {
                    broadcast_muc_muji_clear_to_remaining_resumable(
                        state,
                        &room_jid,
                        jid,
                        &outcome,
                        Some(LeaveFanOutProgress {
                            skip: &NO_SKIP,
                            record: Some((
                                &state.deps.protocol.pending_local_muc_departures,
                                &in_flight,
                            )),
                        }),
                    )
                    .await
                } else {
                    LeaveFanOutResult::completed()
                };
                if leave_fanout.completed && muji_fanout.completed {
                    if !maybe_evict_empty_room(state, &room_jid, &outcome).await {
                        completed = false;
                    }
                    acknowledge_in_flight(
                        &state.deps.protocol.pending_local_muc_departures,
                        &room_actor,
                        &in_flight,
                        outcome.acknowledge,
                    );
                } else {
                    // Fan-out timed out with unfinished remote recipients: keep
                    // the actor's departure receipt unacknowledged and hand the
                    // accumulated `notified` set off to the per-room janitor
                    // retry so remaining occupants are notified without
                    // re-notifying peers already reached.
                    state
                        .deps
                        .protocol
                        .pending_local_muc_departures
                        .handoff_in_flight_to_retry(&in_flight);
                }
            }
            Ok(LeaveDisposition::Deferred { watermark }) => {
                completed = false;
                // Replace the write-ahead entry (selector `Any`) with the
                // watermark-bound deferral the actor answered with, so the
                // retry targets exactly the sessions that existed now.
                state
                    .deps
                    .protocol
                    .pending_local_muc_departures
                    .complete_in_flight(&in_flight);
                state.deps.protocol.pending_local_muc_departures.record(
                    LocalDepartureItem::RoomDeparture {
                        room: room_jid,
                        jid: jid.clone(),
                        cause: OccupancyLeaveCause::Disconnect,
                        selector: match session {
                            LeaveSessionSelector::Generation(_) => session,
                            LeaveSessionSelector::Any
                            | LeaveSessionSelector::JoinedAtOrBefore(_) => {
                                LeaveSessionSelector::JoinedAtOrBefore(watermark)
                            }
                        },
                        attempt,
                        notified: HashSet::new(),
                        removal,
                    },
                );
            }
            Ok(LeaveDisposition::Suppressed {
                attempt: acknowledge,
                ..
            }) => {
                acknowledge_in_flight(
                    &state.deps.protocol.pending_local_muc_departures,
                    &room_actor,
                    &in_flight,
                    acknowledge,
                );
            }
            Ok(
                disposition @ (LeaveDisposition::NotOccupant | LeaveDisposition::Superseded { .. }),
            ) => {
                match disposition {
                    LeaveDisposition::NotOccupant => {
                        waddle_xmpp::telemetry::reliability::increment_muc_cleanup_not_occupant()
                    }
                    LeaveDisposition::Superseded { .. } => {
                        waddle_xmpp::telemetry::reliability::increment_muc_cleanup_superseded()
                    }
                    _ => unreachable!(),
                }
                state
                    .deps
                    .protocol
                    .pending_local_muc_departures
                    .complete_in_flight(&in_flight);
            }
            Err(LeaveAskFailure::Timeout) => {
                // Never enqueued, or enqueued with the reply lost: the retry
                // carries the same attempt id so a completed departure replays
                // its retained outcome instead of `NotOccupant`. A timeout
                // proves nothing about the seal: retain the departure itself,
                // not a retirement watch.
                completed = false;
                state
                    .deps
                    .protocol
                    .pending_local_muc_departures
                    .complete_in_flight(&in_flight);
                state.deps.protocol.pending_local_muc_departures.record(
                    LocalDepartureItem::RoomDeparture {
                        room: room_jid.clone(),
                        jid: jid.clone(),
                        cause: OccupancyLeaveCause::Disconnect,
                        selector: session,
                        attempt,
                        notified: HashSet::new(),
                        removal,
                    },
                );
                warn!(room = %room_jid, jid = %jid, "MUC leave ask timed out on disconnect; retained for retry");
            }
            Err(error @ (LeaveAskFailure::Handler(_) | LeaveAskFailure::Transport)) => {
                completed = false;
                state
                    .deps
                    .protocol
                    .pending_local_muc_departures
                    .complete_in_flight(&in_flight);
                state.deps.protocol.pending_local_muc_departures.record(
                    LocalDepartureItem::ConfirmRetired {
                        room: room_jid.clone(),
                        jid: jid.clone(),
                        actor: room_actor.id(),
                        cause: OccupancyLeaveCause::Disconnect,
                        selector: session,
                        attempt,
                        notified: HashSet::new(),
                        removal,
                    },
                );
                warn!(
                    room = %room_jid,
                    jid = %jid,
                    error = ?error,
                    "Failed to remove disconnected user from MUC room; waiting for actor retirement"
                );
            }
        }
    }
    completed
}

#[cfg(feature = "clustering")]
fn remote_membership_leave_origin(membership: &RemoteMucMembershipSnapshot) -> MucProxyOrigin {
    MucProxyOrigin::Connection(membership.occupant_session())
}

/// Taking a membership hides it from ordinary reconciliation. Retain custody
/// through every cleanup await, including unattempted rooms, so a cancelled
/// bind restores its exact-generation obligations for the next attempt.
#[cfg(feature = "clustering")]
struct RemoteMucCleanupGuard<'a> {
    memberships: &'a super::state::RemoteMucMemberships,
    snapshot: super::state::RemoteMucMembershipSnapshot,
    armed: bool,
}

#[cfg(feature = "clustering")]
impl RemoteMucCleanupGuard<'_> {
    fn restore(&mut self) {
        // Disarm before publishing Active: another cleanup can immediately
        // take the same membership generation, and now owns its tombstone.
        self.armed = false;
        self.memberships.restore_snapshot_if_current(&self.snapshot);
    }

    fn retain_failed(&mut self, state: &WebSocketState) {
        self.armed = false;
        retain_failed_remote_muc_cleanup(state, &mut self.snapshot);
    }

    fn forget(&mut self) {
        self.armed = false;
        self.memberships.forget_snapshot_if_current(&self.snapshot);
    }
}

#[cfg(feature = "clustering")]
impl Drop for RemoteMucCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.memberships.restore_snapshot_if_current(&self.snapshot);
        }
    }
}

#[cfg(feature = "clustering")]
async fn cleanup_remote_muc_presence(
    state: &WebSocketState,
    jid: &FullJid,
    cleanup_origin: Option<&OrderedRelayRouteOrigin>,
    remote_ceiling: u64,
    connection_generation: MembershipGenerationFilter,
    retry_policy: RemoteCleanupRetryPolicy,
) -> bool {
    let inventory = &state.deps.protocol.remote_muc_memberships;
    let mut memberships: Vec<_> = state
        .deps
        .protocol
        .remote_muc_memberships
        .take_for_occupant_below_with_session(jid, remote_ceiling, connection_generation)
        .into_iter()
        .map(|snapshot| RemoteMucCleanupGuard {
            memberships: inventory,
            snapshot,
            armed: true,
        })
        .collect();
    if memberships.is_empty() {
        return true;
    }
    let mut completed = true;
    let now = std::time::Instant::now();
    // Taking/restoring keeps the existing generation fence. Routine sweeps
    // during backoff neither consume attempts nor slide the stored deadline.
    // An explicit bind must not wait for janitor scheduling after recovery.
    memberships.retain_mut(|membership| {
        if membership.snapshot.retry.ready(now)
            || (retry_policy == RemoteCleanupRetryPolicy::ImmediateExactGeneration
                && matches!(connection_generation, MembershipGenerationFilter::Only(_)))
        {
            true
        } else {
            completed = false;
            membership.restore();
            false
        }
    });
    if memberships.is_empty() {
        return completed;
    }
    let Some(bridge) = state
        .deps
        .app_state
        .clustering_claims
        .ordered_relay_delivery_bridge
        .as_ref()
    else {
        for membership in &mut memberships {
            membership.retain_failed(state);
        }
        return false;
    };
    #[cfg(test)]
    if let Ok((reached, release)) = REMOTE_MUC_CLEANUP_TAKEN_GATE.try_with(Clone::clone) {
        reached.notify_one();
        release.notified().await;
    }
    let origin = match cleanup_origin.cloned() {
        Some(origin) => Some(origin),
        None => acquire_remote_muc_cleanup_origin(state, jid).await,
    };
    let acquired_user_actor_origin = cleanup_origin.is_none() && origin.is_some();
    for mut custody in memberships {
        let membership = &custody.snapshot;
        let room_jid = membership.room().clone();
        let nick = membership.nick().to_string();
        let Ok(occupant) = room_jid.clone().with_resource_str(&nick) else {
            completed = false;
            custody.retain_failed(state);
            continue;
        };
        let _remote_muc_membership_guard = state
            .deps
            .protocol
            .remote_muc_memberships
            .lock_snapshot(membership)
            .await;
        if !state
            .deps
            .protocol
            .remote_muc_memberships
            .snapshot_is_current_tombstone(membership)
        {
            debug!(
                room = %room_jid,
                nick = %nick,
                jid = %jid,
                "skipped stale remote MUC unavailable cleanup after newer membership generation"
            );
            custody.armed = false;
            continue;
        }
        let occupant_session = membership.occupant_session();
        let _ = super::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
            state,
            &room_jid,
            jid,
            occupant_session,
            waddle_sfu::UnboundOccupantPolicy::Keep,
            None,
        );
        // An ending connection leaves through the room-request mailbox
        // where the mailbox carries the room; the relayed replay below is
        // for every other case.
        if commit_room_leave_for_ending_connection(
            state,
            jid,
            &room_jid,
            &nick,
            connection_generation,
        )
        .await
        {
            custody.forget();
            continue;
        }
        let mut presence =
            xmpp_parsers::presence::Presence::new(xmpp_parsers::presence::Type::Unavailable);
        presence.from = Some(jid::Jid::from(jid.clone()));
        presence.to = Some(occupant.clone().into());
        let stanza = Stanza::Presence(presence);
        let mut decision = match origin.as_ref() {
            Some(origin) => {
                bridge
                    .try_proxy_muc_remote_decision(
                        &room_jid,
                        &stanza,
                        OrderedRelayMucProxyKind::OccupantPresence,
                        remote_membership_leave_origin(membership),
                        origin,
                        None,
                    )
                    .await
            }
            None => MucProxyRouteDecision::OriginUnavailable,
        };
        // A janitor has no live registration. A live sibling can keep the
        // UserActor claim foreign indefinitely, so forward the exact recorded
        // generation through that owner instead of waiting for its release.
        if matches!(
            remote_muc_cleanup_disposition(&decision),
            RemoteMucCleanupDisposition::RetryableFailure
        ) {
            decision = bridge
                .cleanup_muc_via_user_owner(jid, &occupant, occupant_session)
                .await;
        }
        match remote_muc_cleanup_disposition(&decision) {
            RemoteMucCleanupDisposition::Converged => {
                debug!(
                    room = %room_jid,
                    nick = %nick,
                    jid = %jid,
                    "remote MUC unavailable relayed; membership cleaned up"
                );
                custody.forget();
            }
            // #1249: the previously-warned benign cases. A locally-owned
            // room claim means the local `LeaveByRealJid` loop that runs
            // right after this pass converges the occupancy; an unclaimed
            // room has no live RoomActor anywhere, so there is no remote
            // occupancy left to clean. Both forget the membership so the
            // recurring un-actionable warn is gone AND the entry stops
            // resurrecting.
            RemoteMucCleanupDisposition::NoRemoteOccupancy => {
                debug!(
                    room = %room_jid,
                    nick = %nick,
                    jid = %jid,
                    decision = ?decision,
                    "remote MUC membership has no remote occupancy (room local or unclaimed); \
                     local cleanup path is authoritative"
                );
                custody.forget();
            }
            RemoteMucCleanupDisposition::UncertainCommit => {
                completed = false;
                debug!(
                    room = %room_jid,
                    nick = %nick,
                    jid = %jid,
                    decision = ?decision,
                    "remote MUC unavailable cleanup commit uncertain; keeping retry provenance"
                );
                custody.retain_failed(state);
            }
            // #1249: the harmful case. Restore the membership so the
            // reconciliation janitor re-drives the relay until the remote
            // node/claim recovers — the cleanup is now convergent instead
            // of one-shot.
            RemoteMucCleanupDisposition::RetryableFailure => {
                completed = false;
                // Expected ownership contention is debug-only; genuine relay
                // failures share a per-full-JID warning budget across rooms.
                if matches!(
                    decision,
                    crate::clustering::route_bridge::MucProxyRouteDecision::OriginUnavailable
                ) {
                    debug!(
                        room = %room_jid,
                        nick = %nick,
                        jid = %jid,
                        "remote MUC unavailable cleanup deferred: origin claim held \
                         elsewhere; membership kept for janitor re-drive"
                    );
                } else if state
                    .deps
                    .protocol
                    .remote_muc_memberships
                    .should_warn_cleanup(jid)
                {
                    warn!(
                        room = %room_jid,
                        nick = %nick,
                        jid = %jid,
                        decision = ?decision,
                        "failed to relay remote MUC unavailable during disconnect cleanup; \
                         membership kept for janitor re-drive"
                    );
                }
                custody.retain_failed(state);
            }
        }
    }
    if acquired_user_actor_origin {
        completed &= reap_remote_muc_cleanup_origin_if_empty(state, jid).await;
    }
    completed
}

#[cfg(feature = "clustering")]
fn retain_failed_remote_muc_cleanup(
    state: &WebSocketState,
    membership: &mut super::state::RemoteMucMembershipSnapshot,
) {
    if membership.retry.failed(std::time::Instant::now()) {
        info!(room = %membership.room(), "remote MUC cleanup active retry budget exhausted; retained for 15-minute reconciliation");
    }
    state
        .deps
        .protocol
        .remote_muc_memberships
        .restore_snapshot_if_current(membership);
}

/// How the disconnect-cleanup pass converges one remote MUC membership
/// after a relay decision (#1249).
#[cfg(feature = "clustering")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteMucCleanupDisposition {
    /// The unavailable was delivered remotely — forget the membership.
    Converged,
    /// No remote occupancy can exist (room claim locally owned, or no
    /// claim row at all) — forget the membership; the local room path
    /// is authoritative.
    NoRemoteOccupancy,
    /// The relay may have committed remotely; keep the membership so a
    /// re-drive can settle it, but don't warn — this is the expected
    /// ambiguous-network case.
    UncertainCommit,
    /// The relay definitively did not run (remote unreachable, claim
    /// lookup failure, origin claim held elsewhere). Keep the
    /// membership; the reconciliation janitor re-drives it.
    RetryableFailure,
}

#[cfg(feature = "clustering")]
fn remote_muc_cleanup_disposition(decision: &MucProxyRouteDecision) -> RemoteMucCleanupDisposition {
    use crate::clustering::route_bridge::{MucProxyRouteDecision, OrderedRelayMucProxyOutcome};
    match decision {
        MucProxyRouteDecision::Attempted(attempt) => match &attempt.outcome {
            OrderedRelayMucProxyOutcome::Delivered(_) => RemoteMucCleanupDisposition::Converged,
            OrderedRelayMucProxyOutcome::PendingFrames { .. }
            | OrderedRelayMucProxyOutcome::MaybeCommitted
            | OrderedRelayMucProxyOutcome::JoinMaybeCommitted => {
                RemoteMucCleanupDisposition::UncertainCommit
            }
            OrderedRelayMucProxyOutcome::Unavailable | OrderedRelayMucProxyOutcome::Dropped => {
                RemoteMucCleanupDisposition::RetryableFailure
            }
        },
        MucProxyRouteDecision::RoomClaimUnavailable | MucProxyRouteDecision::OriginUnavailable => {
            RemoteMucCleanupDisposition::RetryableFailure
        }
        MucProxyRouteDecision::LocalRoom | MucProxyRouteDecision::RoomUnclaimed => {
            RemoteMucCleanupDisposition::NoRemoteOccupancy
        }
    }
}

#[cfg(feature = "clustering")]
fn clustered_user_actor_cleanup_origin(jid: &FullJid) -> Option<OrderedRelayRouteOrigin> {
    let entity = waddle_xmpp::ownership::Entity::new(
        waddle_xmpp::ownership::EntityType::UserActor,
        jid.to_bare().to_string(),
    );
    Some(OrderedRelayRouteOrigin {
        kind: OrderedRelayRouteOriginKind::Entity(entity.clone()),
        sender_entity: entity,
        inbound_sequence: 0,
        handoff: None,
    })
}

/// Preferred ordered-relay origin for a disconnecting session's MUC
/// cleanup (#1249). When this socket was registered as a REMOTE-owned
/// resource (its `UserActor` claim is held by the node hosting the
/// user's other device — the exact case that used to fail with
/// `failed to relay remote MUC unavailable during disconnect cleanup`),
/// the cleanup must relay through the remote-resource origin path: the
/// user-owning node holds the origin claim and forwards the unavailable
/// to the room owner. Falls back to the local `UserActor` entity origin
/// when the socket is not remote-registered.
#[cfg(feature = "clustering")]
async fn clustered_cleanup_origin(
    state: &WebSocketState,
    jid: &FullJid,
    owner: &waddle_xmpp::registry::LocalConnectionBindingId,
) -> Option<OrderedRelayRouteOrigin> {
    if let Some(bridge) = state
        .deps
        .app_state
        .clustering_claims
        .ordered_relay_delivery_bridge
        .as_ref()
    {
        if let Some(remote) = bridge.remote_resource_origin_if_owner(jid, owner).await {
            return Some(OrderedRelayRouteOrigin {
                kind: OrderedRelayRouteOriginKind::RemoteResource(remote),
                sender_entity: waddle_xmpp::ownership::Entity::new(
                    waddle_xmpp::ownership::EntityType::UserActor,
                    jid.to_bare().to_string(),
                ),
                inbound_sequence: 0,
                handoff: None,
            });
        }
    }
    clustered_user_actor_cleanup_origin(jid)
}

#[cfg(not(feature = "clustering"))]
async fn clustered_cleanup_origin(
    _state: &WebSocketState,
    _jid: &FullJid,
    _owner: &waddle_xmpp::registry::LocalConnectionBindingId,
) -> Option<OrderedRelayRouteOrigin> {
    None
}

#[cfg(feature = "clustering")]
async fn acquire_remote_muc_cleanup_origin(
    state: &WebSocketState,
    jid: &FullJid,
) -> Option<OrderedRelayRouteOrigin> {
    let bare_jid = jid.to_bare();
    let entity = waddle_xmpp::ownership::Entity::new(
        waddle_xmpp::ownership::EntityType::UserActor,
        bare_jid.to_string(),
    );
    // Ownership observations are advisory: the registry still performs the
    // fenced acquisition. Do not repeatedly ask it to acquire a live foreign
    // claim; restored snapshots retain responsibility for the reconciler.
    match remote_muc_cleanup_claim_available(&state.deps.app_state.clustering_claims, &entity).await
    {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            if state
                .deps
                .protocol
                .remote_muc_memberships
                .should_warn_cleanup(jid)
            {
                warn!(jid = %jid, error = %error, "failed to observe UserActor claim for remote MUC cleanup");
            }
            return None;
        }
    }
    match state
        .deps
        .protocol
        .user_registry
        .ask(waddle_xmpp::registry::GetOrCreateUser { bare_jid })
        .mailbox_timeout(std::time::Duration::from_secs(2))
        .reply_timeout(std::time::Duration::from_secs(2))
        .await
    {
        Ok(_) => Some(OrderedRelayRouteOrigin {
            kind: OrderedRelayRouteOriginKind::Entity(entity.clone()),
            sender_entity: entity,
            inbound_sequence: 0,
            handoff: None,
        }),
        Err(kameo::error::SendError::HandlerError(
            waddle_xmpp::registry::UserRegistryError::ClaimHeldByAnotherNode(_),
        )) => {
            // A holder can win between the observation and acquisition.
            debug!(jid = %jid, "remote MUC cleanup deferred to live UserActor claim holder");
            None
        }
        Err(error) => {
            if state
                .deps
                .protocol
                .remote_muc_memberships
                .should_warn_cleanup(jid)
            {
                warn!(jid = %jid, error = ?error, "failed to acquire UserActor claim for remote MUC cleanup");
            }
            None
        }
    }
}

#[cfg(feature = "clustering")]
#[derive(Debug, thiserror::Error)]
enum RemoteMucCleanupClaimObservationError {
    #[error("claim-store observation failed: {0}")]
    Store(#[from] waddle_xmpp::ownership::ClaimError),
    #[error("claim-store observation timed out")]
    TimedOut,
    #[error("local claim identity is unavailable")]
    NodeIdentityUnavailable,
}

#[cfg(feature = "clustering")]
async fn remote_muc_cleanup_claim_available(
    claims: &ClusteringHandles,
    entity: &waddle_xmpp::ownership::Entity,
) -> Result<bool, RemoteMucCleanupClaimObservationError> {
    let (Some(store), Some(identity)) = (&claims.claim_store, &claims.node_identity) else {
        return if claims.claim_store.is_none() {
            Ok(true)
        } else {
            Err(RemoteMucCleanupClaimObservationError::NodeIdentityUnavailable)
        };
    };
    let claim = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        store.current_claim(entity),
    )
    .await
    .map_err(|_| RemoteMucCleanupClaimObservationError::TimedOut)??;
    Ok(super::remote_muc_retry::cleanup_claim_is_available(
        claim.as_ref(),
        &identity.current(),
    ))
}

#[cfg(feature = "clustering")]
async fn reap_remote_muc_cleanup_origin_if_empty(state: &WebSocketState, jid: &FullJid) -> bool {
    let bare_jid = jid.to_bare();
    match state
        .deps
        .protocol
        .user_registry
        .ask(waddle_xmpp::registry::ReapUserIfEmpty { bare_jid })
        .await
    {
        Ok(_) => true,
        Err(error) => {
            warn!(
                jid = %jid,
                error = ?error,
                "failed to reap empty UserActor after remote MUC cleanup"
            );
            false
        }
    }
}

#[cfg(not(feature = "clustering"))]
async fn cleanup_remote_muc_presence(
    _state: &WebSocketState,
    _jid: &FullJid,
    _cleanup_origin: Option<&OrderedRelayRouteOrigin>,
    _remote_ceiling: u64,
    _connection_generation: MembershipGenerationFilter,
    _retry_policy: RemoteCleanupRetryPolicy,
) -> bool {
    true
}

pub(super) async fn cleanup_invalidated_detached_session(
    state: &WebSocketState,
    detached: waddle_xmpp::stream_management::DetachedSession,
    replacement_owner: Option<&waddle_xmpp::registry::LocalConnectionBindingId>,
) {
    // Terminal invalidation: this stream can never resume, so its ingress-
    // shadow enrollment gate must not outlive it (a fresh bind mints a new
    // stream id, and the expiry janitor never sees an invalidated session).
    retire_ingress_stream(
        state,
        &waddle_xmpp::pending_delivery::SmSessionId::new(detached.stream_id.clone()),
    )
    .await;
    // `entry_if_owner` is a READ-ONLY ownership check — it does NOT remove the
    // DashMap entry. It gates whether we attempt cleanup at all: if the
    // replacement (the freshly-bound session that triggered this invalidation)
    // already owns the slot, there is nothing of the old session's to clean up.
    let replacement_is_current_owner = replacement_owner.is_some_and(|owner| {
        state
            .deps
            .protocol
            .connection_registry
            .entry_if_owner(&detached.jid, owner)
            .is_some()
    });
    if !replacement_is_current_owner {
        // Remove the DashMap entry ONLY if it is still this exact invalidated
        // session's, gated on its own SM stream id (Greptile P1 on PR #1177) —
        // NOT a plain `unregister`. A plain unregister removes whatever holds
        // the full JID, which can be an UNRELATED live session S3 that bound the
        // same resource concurrently; the mirror below (keyed on the removed
        // entry's token) would then evict S3 from the actor tree too, and under
        // Slice 1 that silently drops S3 from bare-JID routing on both paths.
        // The invalidated session was normally already pruned at detach, so this
        // returns `None` and the mirror is skipped; if it somehow lingered, only
        // its own entry (matching stream id) is removed.
        let removed_entry = state
            .deps
            .protocol
            .connection_registry
            .unregister_if_sm_stream_id(
                &detached.jid,
                &waddle_xmpp::pending_delivery::SmSessionId::new(detached.stream_id.clone()),
            );
        if let Some(entry) = removed_entry {
            retire_binding(state, &detached.jid, &entry.binding_id()).await;
            retire_remote_binding(state, &detached.jid, &entry.binding_id()).await;
        }
        // XEP-0115 §6: clear the resource→ver mapping AND any stuck
        // pending disco#info resolution for this resource so an
        // unresumed detached session doesn't leak indefinitely. Gated on no
        // UNRELATED live session holding the resource: a same-FullJID
        // replacement that bound while the invalidation awaited owns this
        // mapping now (it re-published its caps at bind), and dropping it
        // would hide the live resource from PEP +notify fan-out.
        let unrelated_replacement_live = state
            .deps
            .protocol
            .connection_registry
            .entry(&detached.jid)
            .is_some_and(|entry| {
                entry
                    .sm_stream_id()
                    .as_ref()
                    .map(waddle_xmpp::pending_delivery::SmSessionId::as_str)
                    != Some(detached.stream_id.as_str())
            });
        if !unrelated_replacement_live {
            state
                .deps
                .protocol
                .caps_resolver
                .drop_resource(&detached.jid);
        }
    }
    // Same rule as the unclean-disconnect path: the helper suppresses
    // the broadcast ONLY when the current registry entry is
    // presence-AVAILABLE. A replacement that merely OWNS the slot but
    // never sent presence has broadcast nothing yet — suppressing here
    // would pin subscribers on this detached session's stale available
    // forever if the replacement stays silent. So we pass the detached
    // session's own availability unchanged and let the helper decide.
    broadcast_unavailable_if_no_replacement(state, &detached.jid, detached.presence_available)
        .await;
    // Generation-scoped (#1703): a live same-FullJID replacement keeps the
    // rooms it re-joined (`Superseded`); the rooms it did not re-join are
    // only this detached session's to converge, so the sweep always runs.
    cleanup_muc_presence(
        state,
        &detached.jid,
        LeaveSessionSelector::Generation(detached.occupancy_session),
        MucRemovalCause::Voluntary,
    )
    .await;
}

pub(crate) async fn get_room_actor(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Option<ActorRef<RoomActor>> {
    match get_room_actor_result(state, room_jid).await {
        Ok(actor) => actor,
        Err(error) => {
            warn!(room = %room_jid, error = %error, "Failed to get room actor");
            None
        }
    }
}

/// Typed room lookup for protocol paths where an unpublished restore is not
/// equivalent to an absent room. Callers must map reconciliation to a
/// wait-class response or coalesce through `GetOrCreateRoom`; they must never
/// run room-creation authorization based on that transient state.
pub(crate) async fn get_room_actor_result(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<Option<ActorRef<RoomActor>>, RoomRegistryError> {
    let registry = RoomRegistry::wrap(state.deps.protocol.room_registry.clone());
    registry.get_room(room_jid.clone()).await
}

/// Register owner-IQ cleanup before starting its destroy. If the registry
/// reply is lost after the durable commit, reconciliation carries this same
/// typed snapshot into [`drain_destroy_completions`].
pub(crate) async fn register_destroy_completion(
    state: &WebSocketState,
    completion: waddle_xmpp::muc::room_registry_actor::DestroyCompletion,
) -> Result<(), RoomRegistryError> {
    RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .register_destroy_completion(completion)
        .await
}

/// Forget owner-IQ work after a destroy was conclusively refused before the
/// registry could attach it to a retained attempt.
pub(crate) async fn cancel_destroy_completion_attempt(
    state: &WebSocketState,
    attempt: waddle_xmpp::muc::DestroyAttemptId,
) {
    if let Err(error) = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .cancel_destroy_completion_attempt(attempt)
        .await
    {
        warn!(%error, "Failed to discard refused MUC destroy completion");
    }
}

/// Run every registry-completed owner destroy at the server boundary. A
/// normal owner IQ supplies its own session so its final presence can be
/// returned inline; reconciliation sends all presence through the connection
/// registry because the original frame already received a retryable error.
pub(crate) async fn drain_destroy_completions(
    state: &WebSocketState,
    inline_session: Option<&FullJid>,
) -> ResponseBatch {
    let completions = match RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .take_destroy_completions()
        .await
    {
        Ok(completions) => completions,
        Err(error) => {
            warn!(error = %error, "Failed to drain completed MUC destroy work");
            return ResponseBatch::default();
        }
    };
    let mut batch = ResponseBatch::default();
    for completion in completions {
        let attempt = completion.attempt;
        #[cfg(feature = "clustering")]
        let clustered = state
            .deps
            .app_state
            .clustering_claims
            .muc_durable_store
            .is_some();
        #[cfg(not(feature = "clustering"))]
        let clustered = false;
        // A local completion is proof that the non-clustered registry
        // committed its destroy. Do not let the persisted janitor infer that
        // proof from an inert row: it cannot distinguish a committed destroy
        // from an in-flight or refused intent.
        if !clustered
            && !super::handlers::iq::muc_owner_moderation::arm_destroy_completion_recovery(
                state, attempt,
            )
            .await
        {
            if let Err(error) = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                .requeue_destroy_completion(attempt)
                .await
            {
                warn!(%error, "Failed to retain MUC destroy completion after non-clustered arming failure");
            }
            continue;
        }
        let Some(lease) =
            super::handlers::iq::muc_owner_moderation::claim_persisted_destroy_completion(
                state, attempt,
            )
            .await
        else {
            match super::handlers::iq::muc_owner_moderation::persisted_destroy_completion_exists(
                state, attempt,
            )
            .await
            {
                Some(false) => {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .ack_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to acknowledge MUC destroy completion already finalized by another node");
                    }
                }
                Some(true) | None => {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .requeue_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to retain MUC destroy completion without a durable lease");
                    }
                }
            }
            continue;
        };
        match super::handlers::iq::muc_owner_moderation::complete_leased_destroy_completion(
            state,
            &lease,
            inline_session,
        )
        .await
        {
            Ok(completion_frames) => {
                let persisted_acknowledged = super::handlers::iq::muc_owner_moderation::finalize_persisted_destroy_completion(state, &lease, true).await;
                waddle_xmpp::telemetry::authority::record_destroy_completion(
                    if persisted_acknowledged {
                        waddle_xmpp::telemetry::attributes::DestroyCompletionOutcome::Completed
                    } else {
                        waddle_xmpp::telemetry::attributes::DestroyCompletionOutcome::Retried
                    },
                );
                if persisted_acknowledged {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .ack_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to acknowledge completed MUC destroy cleanup");
                    }
                } else {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .requeue_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to retain MUC destroy completion after durable acknowledgement failure");
                    }
                }
                batch.append_batch(completion_frames);
            }
            Err(()) => {
                waddle_xmpp::telemetry::authority::record_destroy_completion(
                    waddle_xmpp::telemetry::attributes::DestroyCompletionOutcome::Failed,
                );
                let _ = super::handlers::iq::muc_owner_moderation::finalize_persisted_destroy_completion(state, &lease, false).await;
                if let Err(error) = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                    .requeue_destroy_completion(attempt)
                    .await
                {
                    warn!(%error, "Failed to requeue incomplete MUC destroy cleanup");
                }
            }
        }
    }
    super::handlers::iq::muc_owner_moderation::drain_persisted_destroy_completions(state).await;
    batch
}

pub(crate) async fn drain_destroy_completion_attempt(
    state: &WebSocketState,
    attempt: waddle_xmpp::muc::DestroyAttemptId,
    inline_session: Option<&FullJid>,
) -> Result<ResponseBatch, ()> {
    let local_completion = match RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .take_destroy_completion_attempt(attempt)
        .await
    {
        Ok(completion) => completion,
        Err(error) => {
            warn!(
                attempt = %attempt.as_uuid(),
                error = %error,
                "Failed to lease exact completed MUC destroy work"
            );
            None
        }
    };
    if local_completion.is_some() {
        #[cfg(feature = "clustering")]
        let clustered = state
            .deps
            .app_state
            .clustering_claims
            .muc_durable_store
            .is_some();
        #[cfg(not(feature = "clustering"))]
        let clustered = false;
        if !clustered
            && !super::handlers::iq::muc_owner_moderation::arm_destroy_completion_recovery(
                state, attempt,
            )
            .await
        {
            if let Err(error) = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                .requeue_destroy_completion(attempt)
                .await
            {
                warn!(%error, "Failed to retain exact MUC destroy completion after non-clustered arming failure");
            }
            return Err(());
        }
    }
    #[cfg(feature = "test-support")]
    crate::muc_destroy_completion_seam::hold_inline_claim(attempt).await;
    // The destroy armed this row leased to its requester, so no janitor
    // can have it while that lease is live. A row armed without that lease,
    // or one whose lease lapsed unclaimed, is claimed like any due row.
    let lease = match super::handlers::iq::muc_owner_moderation::claim_inline_destroy_completion(
        state, attempt,
    )
    .await
    {
        Some(lease) => Some(lease),
        None => {
            super::handlers::iq::muc_owner_moderation::claim_persisted_destroy_completion(
                state, attempt,
            )
            .await
        }
    };
    let Some(lease) = lease else {
        if local_completion.is_some() {
            match super::handlers::iq::muc_owner_moderation::persisted_destroy_completion_exists(
                state, attempt,
            )
            .await
            {
                Some(false) => {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .ack_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to acknowledge exact MUC destroy completion already finalized by another node");
                    }
                }
                Some(true) | None => {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .requeue_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to retain exact MUC destroy completion without a durable lease");
                    }
                }
            }
        }
        return Err(());
    };
    match super::handlers::iq::muc_owner_moderation::complete_leased_destroy_completion(
        state,
        &lease,
        inline_session,
    )
    .await
    {
        Ok(frames) => {
            let persisted_acknowledged =
                super::handlers::iq::muc_owner_moderation::finalize_persisted_destroy_completion(
                    state, &lease, true,
                )
                .await;
            if local_completion.is_some() {
                if persisted_acknowledged {
                    if let Err(error) =
                        RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                            .ack_destroy_completion(attempt)
                            .await
                    {
                        warn!(%error, "Failed to acknowledge exact completed MUC destroy cleanup");
                    }
                } else if let Err(error) =
                    RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                        .requeue_destroy_completion(attempt)
                        .await
                {
                    warn!(%error, "Failed to retain exact MUC destroy completion after durable acknowledgement failure");
                }
            }
            Ok(frames)
        }
        Err(()) => {
            let _ =
                super::handlers::iq::muc_owner_moderation::finalize_persisted_destroy_completion(
                    state, &lease, false,
                )
                .await;
            if local_completion.is_some() {
                if let Err(error) = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                    .requeue_destroy_completion(attempt)
                    .await
                {
                    warn!(%error, "Failed to requeue exact incomplete MUC destroy cleanup");
                }
            }
            Err(())
        }
    }
}

/// Get or create the room via the registry. The returned
/// [`RoomAcquisition`] carries the registry-authoritative created-bit
/// (#1134): only the caller that observes `RoomCreation::Created`
/// actually created the room and may grant itself the XEP-0045
/// §10.1.1 creator Owner.
///
/// ADR-0017 Phase 3 Slice 7 FIX 6 (council-adjudicated): returns the
/// registry's typed `Err` rather than collapsing every failure (including
/// `RoomRegistryError::ClaimHeldByAnotherNode`) into `None` — a caller that
/// only sees `None` cannot distinguish "another node genuinely owns this
/// room right now" (a conformant, recoverable `<resource-constraint/>`
/// bounce per XEP-0045) from any other registry failure, and the MUC join
/// path's previous `let Some(actor) = ... else { return vec![] }` silently
/// dropped the join with NO presence reply at all in every such case.
pub(crate) async fn get_or_create_room_actor(
    state: &WebSocketState,
    room_jid: &BareJid,
    config: RoomConfig,
    waddle_id: String,
    channel_id: String,
) -> Result<RoomAcquisition, RoomRegistryError> {
    RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .get_or_create_room(room_jid.clone(), waddle_id, channel_id, config)
        .await
        .inspect_err(|error| {
            if matches!(
                error,
                RoomRegistryError::ClaimHeldByAnotherNode(_)
                    | RoomRegistryError::OwnershipReconciliationPending(_)
            ) {
                debug!(
                    room = %room_jid,
                    %error,
                    "Room actor ownership is not locally available"
                );
            } else {
                warn!(room = %room_jid, %error, "Failed to get or create room actor");
            }
        })
}

/// Whether `room_jid` names a room of the MUC service of a tenant of this
/// process. The one room registry holds the rooms of every tenant's MUC
/// service, each under its own address.
pub(crate) async fn is_muc_room_jid(state: &WebSocketState, room_jid: &BareJid) -> bool {
    state
        .tenant_for_address(room_jid)
        .is_some_and(|tenant| tenant.is_muc(room_jid.domain()))
}

/// Atomically destroy a room via the registry `DestroyRoom` handler
/// (#1261, #1276): it removes the in-memory registry entry AND wipes the
/// clustering durable rows (config/subject/affiliations incl. bans)
/// under one claim fence. On a durable-delete failure it restores the
/// entry and reports [`DestroyRoomOutcome::DurableWipeFailed`], so the
/// room is either fully destroyed or fully intact — never split, and
/// with no separate pre-wipe to roll back (no fail-open window).
///
/// A transport-level ask failure (registry mailbox unavailable,
/// timeout) is surfaced as `Err`, NOT coerced to `NotRegistered`: the
/// atomic handler either fully applied or not at all, so the caller must
/// answer with a retryable wait-class error rather than `item-not-found`.
#[cfg(test)]
pub(crate) async fn destroy_room_actor(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<
    waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome,
    waddle_xmpp::muc::room_registry_actor::RoomRegistryError,
> {
    RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
        .destroy_room(room_jid.clone())
        .await
}

#[cfg(test)]
mod destroy_completion_tests {
    use super::super::tests::create_test_websocket_state;
    use super::*;
    use waddle_xmpp::muc::room_actor::GetSnapshot;
    use waddle_xmpp::muc::room_registry_actor::{CreateInstantRoom, DestroyCompletion};
    use waddle_xmpp::muc::DestroyRequest;

    fn room_jid(local: &str) -> BareJid {
        format!("{local}@muc.example.com")
            .parse()
            .expect("bare jid")
    }

    async fn queue_destroy_completion(
        state: &WebSocketState,
        room_jid: &BareJid,
    ) -> waddle_xmpp::muc::DestroyAttemptId {
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateInstantRoom {
                room_jid: room_jid.clone(),
            })
            .await
            .expect("create instant room")
            .actor_ref;
        let attempt = waddle_xmpp::muc::DestroyAttemptId::generate();
        let snapshot = actor.ask(GetSnapshot).await.expect("snapshot");
        let completion = DestroyCompletion {
            attempt,
            room_jid: room_jid.clone(),
            room: snapshot.room,
            departures: snapshot.departures,
            request: DestroyRequest::default(),
        };
        super::super::handlers::iq::muc_owner_moderation::persist_destroy_completion(
            state,
            &completion,
        )
        .await
        .expect("persist destroy completion");
        register_destroy_completion(state, completion)
            .await
            .expect("register destroy completion");
        assert_eq!(
            RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                .destroy_room_with_attempt(room_jid.clone(), attempt)
                .await
                .expect("destroy with attempt"),
            waddle_xmpp::muc::room_registry_actor::DestroyRoomOutcome::Destroyed,
        );
        attempt
    }

    #[tokio::test]
    async fn exact_inline_destroy_drain_leaves_unrelated_completions_queued() {
        let state = create_test_websocket_state().await;
        let first_room = room_jid("inline-destroy-first");
        let second_room = room_jid("inline-destroy-second");
        let first_attempt = queue_destroy_completion(state.as_ref(), &first_room).await;
        let second_attempt = queue_destroy_completion(state.as_ref(), &second_room).await;

        let frames = drain_destroy_completion_attempt(state.as_ref(), first_attempt, None)
            .await
            .expect("drain exact destroy completion");
        assert!(
            frames.frames.is_empty(),
            "no occupant frames are expected for empty-room destroy cleanup"
        );

        let remaining = RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
            .take_destroy_completion_attempt(second_attempt)
            .await
            .expect("lease exact remaining completion");
        assert!(
            remaining.is_some(),
            "draining one attempt inline must leave unrelated queued cleanup untouched"
        );
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::super::tests::create_test_websocket_state;
    use super::*;
    use waddle_xmpp::muc::room_actor::{Join, LeaveByRealJid};
    use waddle_xmpp::muc::room_registry_actor::{CreateInstantRoom, CreateRoom, RoomCount};
    use waddle_xmpp::muc::RoomConfig;
    use waddle_xmpp_core::{Affiliation, Role};

    fn full_jid(s: &str) -> FullJid {
        s.parse().expect("valid full jid")
    }

    fn room_bare_jid(local: &str) -> BareJid {
        format!("{local}@muc.example.com")
            .parse()
            .expect("bare jid")
    }

    #[cfg(feature = "clustering")]
    #[test]
    fn remote_muc_cleanup_retry_restore_does_not_overwrite_fresh_join() {
        let memberships = crate::server::routes::websocket::state::RemoteMucMemberships::default();
        let occupant = full_jid("alice@example.com/web");
        let room = room_bare_jid("race");

        memberships.record_join(
            &occupant,
            &room,
            "old-nick",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        let snapshot = memberships.take_for_occupant(&occupant);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].room(), &room);
        assert_eq!(snapshot[0].nick(), "old-nick");

        memberships.record_join(
            &occupant,
            &room,
            "fresh-nick",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        memberships.restore_snapshot_if_current(&snapshot[0]);

        assert_eq!(
            memberships.nick_for(&occupant, &room).as_deref(),
            Some("fresh-nick")
        );
    }

    #[cfg(feature = "clustering")]
    #[test]
    fn remote_muc_cleanup_success_leaves_fresh_join_untouched() {
        use crate::clustering::route_bridge::OrderedRelayMucProxyOutcome::Delivered;
        use crate::clustering::route_bridge::{MucProxyRouteAttempt, MucProxyRouteDecision};
        use waddle_xmpp::ingress::RelayTargetIdentity;

        let memberships = crate::server::routes::websocket::state::RemoteMucMemberships::default();
        let occupant = full_jid("alice@example.com/web");
        let room = room_bare_jid("race-success");

        memberships.record_join(
            &occupant,
            &room,
            "old-nick",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        let snapshot = memberships.take_for_occupant(&occupant);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].room(), &room);
        assert_eq!(snapshot[0].nick(), "old-nick");

        memberships.record_join(
            &occupant,
            &room,
            "fresh-nick",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        assert_eq!(
            remote_muc_cleanup_disposition(&MucProxyRouteDecision::Attempted(
                MucProxyRouteAttempt {
                    relay_target: Some(RelayTargetIdentity::relay_node("relay-node")),
                    room_fence: None,
                    outcome: Delivered(Vec::new()),
                }
            )),
            RemoteMucCleanupDisposition::Converged
        );
        memberships.forget_snapshot_if_current(&snapshot[0]);

        assert_eq!(
            memberships.nick_for(&occupant, &room).as_deref(),
            Some("fresh-nick")
        );
    }

    #[cfg(feature = "clustering")]
    #[test]
    fn restored_remote_membership_redrives_with_its_connection_generation() {
        let memberships = crate::server::routes::websocket::state::RemoteMucMemberships::default();
        let occupant = full_jid("alice@example.com/web");
        let room = room_bare_jid("generation-redrive");
        let occupant_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        memberships.record_join(&occupant, &room, "alice", occupant_session);

        let first = memberships.take_for_occupant(&occupant);
        assert_eq!(first.len(), 1);
        assert_eq!(
            remote_membership_leave_origin(&first[0]),
            crate::clustering::ordered_relay::MucProxyOrigin::Connection(occupant_session),
        );

        memberships.restore_snapshot_if_current(&first[0]);
        let retry = memberships.take_for_occupant(&occupant);
        assert_eq!(retry.len(), 1);
        assert_eq!(
            remote_membership_leave_origin(&retry[0]),
            crate::clustering::ordered_relay::MucProxyOrigin::Connection(occupant_session),
            "a retained cleanup must never reconstruct the relay as Any",
        );
    }

    #[tokio::test]
    async fn evicts_empty_instant_room_after_last_leave() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("evict-me");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateInstantRoom {
                room_jid: room_jid.clone(),
            })
            .await
            .expect("create instant room")
            .actor_ref;

        let alice = full_jid("alice@example.com/r1");
        room_actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: "alice".to_string(),
                real_jid: alice.clone(),
                role: Role::Participant,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("alice joins");

        let count_before: usize = state
            .deps
            .protocol
            .room_registry
            .ask(RoomCount)
            .await
            .expect("room count");
        assert_eq!(count_before, 1);

        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = room_actor
            .ask(LeaveByRealJid {
                sender_jid: alice,
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        assert!(outcome.removed_last_session);
        assert_eq!(outcome.occupant_count, 0);
        assert!(!outcome.is_persistent);
        // #1647: acknowledge the departure receipt — an unacknowledged
        // receipt now legitimately vetoes the guarded destroy (EffectsOwed).
        assert_eq!(
            room_actor
                .ask(waddle_xmpp::muc::room_actor::AckDepartureReceipt {
                    attempt: outcome.acknowledge,
                })
                .await
                .expect("ack ask"),
            waddle_xmpp::muc::room_actor::AckDepartureOutcome::Acknowledged
        );

        maybe_evict_empty_room(&state, &room_jid, &outcome).await;

        let count_after: usize = state
            .deps
            .protocol
            .room_registry
            .ask(RoomCount)
            .await
            .expect("room count");
        assert_eq!(
            count_after, 0,
            "empty non-persistent room must be evicted from the registry"
        );
    }

    #[tokio::test]
    async fn does_not_evict_empty_persistent_room() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("keep-me");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(), // persistent: true
            })
            .await
            .expect("create persistent room");

        let alice = full_jid("alice@example.com/r1");
        room_actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: "alice".to_string(),
                real_jid: alice.clone(),
                role: Role::Participant,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("alice joins");

        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = room_actor
            .ask(LeaveByRealJid {
                sender_jid: alice,
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        assert!(outcome.removed_last_session);
        assert_eq!(outcome.occupant_count, 0);
        assert!(
            outcome.is_persistent,
            "default RoomConfig is persistent — outcome must say so"
        );

        maybe_evict_empty_room(&state, &room_jid, &outcome).await;

        let count_after: usize = state
            .deps
            .protocol
            .room_registry
            .ask(RoomCount)
            .await
            .expect("room count");
        assert_eq!(
            count_after, 1,
            "persistent rooms (Waddle channels) must NOT be evicted on empty"
        );
    }

    #[tokio::test]
    async fn does_not_evict_when_other_occupants_remain() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("crowded");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateInstantRoom {
                room_jid: room_jid.clone(),
            })
            .await
            .expect("create instant room")
            .actor_ref;

        let alice = full_jid("alice@example.com/r1");
        let bob = full_jid("bob@example.com/r1");
        for (nick, jid) in [("alice", &alice), ("bob", &bob)] {
            room_actor
                .ask(Join {
                    session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                    nick: nick.to_string(),
                    real_jid: jid.clone(),
                    role: Role::Participant,
                    affiliation: Affiliation::Member,
                })
                .await
                .expect("join");
        }

        let waddle_xmpp::muc::room_actor::LeaveDisposition::Left(outcome) = room_actor
            .ask(LeaveByRealJid {
                sender_jid: alice,
                cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
                session: waddle_xmpp::muc::room_actor::LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            })
            .await
            .expect("leave")
        else {
            panic!("occupant leaves");
        };
        assert_eq!(outcome.occupant_count, 1);

        maybe_evict_empty_room(&state, &room_jid, &outcome).await;

        let count_after: usize = state
            .deps
            .protocol
            .room_registry
            .ask(RoomCount)
            .await
            .expect("room count");
        assert_eq!(
            count_after, 1,
            "room must remain registered while at least one occupant is present"
        );
    }

    /// #1276 Greptile P1 ("Ask Failure Misclassified"): a transport-level
    /// registry ask failure (mailbox gone / timeout) must NOT be coerced
    /// to `Ok(NotRegistered)` — that would answer the owner
    /// `item-not-found` and stop, while the atomic destroy may or may not
    /// have applied. It must surface as `Err` so the caller returns a
    /// retryable wait-class error instead.
    #[tokio::test]
    async fn destroy_room_actor_transport_failure_is_err_not_not_registered() {
        let state = create_test_websocket_state().await;
        let room_jid = room_bare_jid("dead-registry-destroy");

        // Hard-kill the registry so the destroy ask fails at the transport
        // level rather than returning a genuine reply.
        state.deps.protocol.room_registry.kill();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.deps.protocol.room_registry.is_alive() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "registry actor did not die in time"
            );
            tokio::task::yield_now().await;
        }

        let outcome = destroy_room_actor(&state, &room_jid).await;
        assert!(
            outcome.is_err(),
            "a transport-level registry ask failure must surface as Err (→ retryable \
             internal-server-error), never be coerced to Ok(NotRegistered) → \
             item-not-found (#1276 P1-B); got {outcome:?}"
        );
    }
}

#[cfg(all(test, feature = "clustering"))]
mod remote_muc_cleanup_disposition_tests {
    use super::{remote_muc_cleanup_disposition, RemoteMucCleanupDisposition};
    use crate::clustering::route_bridge::{
        MucProxyRouteAttempt, MucProxyRouteDecision, OrderedRelayMucProxyOutcome,
    };
    use waddle_xmpp::ingress::RelayTargetIdentity;

    fn attempted(outcome: OrderedRelayMucProxyOutcome) -> MucProxyRouteDecision {
        MucProxyRouteDecision::Attempted(MucProxyRouteAttempt {
            relay_target: Some(RelayTargetIdentity::relay_node("relay-node")),
            room_fence: None,
            outcome,
        })
    }

    /// #1249: the benign "room claim locally owned" and definitive
    /// "room unclaimed anywhere" cases converge by FORGETTING the
    /// membership (no warn, no ghost resurrection) — pre-fix they were
    /// classified `DefiniteNoEffect` and warned + restored forever.
    #[test]
    fn benign_local_and_unclaimed_rooms_forget_membership() {
        assert_eq!(
            remote_muc_cleanup_disposition(&MucProxyRouteDecision::LocalRoom),
            RemoteMucCleanupDisposition::NoRemoteOccupancy
        );
        assert_eq!(
            remote_muc_cleanup_disposition(&MucProxyRouteDecision::RoomUnclaimed),
            RemoteMucCleanupDisposition::NoRemoteOccupancy
        );
    }

    /// #1249: every failure that could leave a ghost occupant on a
    /// remote node is RETRYABLE — the membership is kept so the
    /// reconciliation janitor re-drives the relay.
    #[test]
    fn harmful_failures_are_retryable() {
        for decision in [
            MucProxyRouteDecision::OriginUnavailable,
            MucProxyRouteDecision::RoomClaimUnavailable,
            attempted(OrderedRelayMucProxyOutcome::Unavailable),
            attempted(OrderedRelayMucProxyOutcome::Dropped),
        ] {
            assert_eq!(
                remote_muc_cleanup_disposition(&decision),
                RemoteMucCleanupDisposition::RetryableFailure,
                "{decision:?} must keep the membership for janitor re-drive"
            );
        }
    }

    #[test]
    fn delivered_converges_and_uncertain_commit_retries_quietly() {
        assert_eq!(
            remote_muc_cleanup_disposition(&attempted(OrderedRelayMucProxyOutcome::Delivered(
                Vec::new(),
            ))),
            RemoteMucCleanupDisposition::Converged
        );
        for outcome in [
            OrderedRelayMucProxyOutcome::MaybeCommitted,
            OrderedRelayMucProxyOutcome::JoinMaybeCommitted,
        ] {
            assert_eq!(
                remote_muc_cleanup_disposition(&attempted(outcome)),
                RemoteMucCleanupDisposition::UncertainCommit
            );
        }
    }
}

#[cfg(all(test, feature = "clustering"))]
mod local_departure_cleanup_tests {
    use super::super::tests::{
        create_test_websocket_state, create_test_websocket_state_with_clustering,
        create_test_websocket_state_with_sfu, create_test_websocket_state_with_sfu_and_clustering,
        register_test_connection, snapshot_room, RecordingSfu,
    };
    use super::*;
    use crate::clustering::ClusteringHandles;
    use jid::{BareJid, FullJid};
    use kameo::actor::ActorRef;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;
    use waddle_sfu::SfuService;
    use waddle_xmpp::muc::durable::{
        DurableRoomState, MucDurableFuture, MucDurableStore, RoomClaimFenceContext,
    };
    use waddle_xmpp::muc::room_actor::{
        GetSnapshot, JoinAffiliationGrant, JoinWithAffiliation, RoomActor,
    };
    use waddle_xmpp::muc::room_registry_actor::{CreateRoom, ListRooms, WireClusteringClaims};
    use waddle_xmpp::muc::{
        RoomCommitError, RoomCommitOutcome, RoomCommittedCoordinates, RoomConfig, RoomLifecycleId,
        RoomMutationEffects, RoomRevision,
    };
    use waddle_xmpp::ownership::{
        ClaimStore, InProcessClaimStore, NodeIdentity, SharedNodeIdentity,
    };
    use waddle_xmpp::Affiliation;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LeaveProjectionMode {
        Succeed,
        OwnershipUnavailable,
        NotOwner,
        Hang,
        Delay(Duration),
    }

    struct CleanupProjectionStore {
        leave_mode: Mutex<LeaveProjectionMode>,
        room_leave_modes: Mutex<HashMap<BareJid, LeaveProjectionMode>>,
        established_fences: Mutex<HashMap<BareJid, RoomClaimFenceContext>>,
        lifecycle: OnceLock<RoomLifecycleId>,
        next_revision: AtomicUsize,
    }

    impl CleanupProjectionStore {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                leave_mode: Mutex::new(LeaveProjectionMode::Succeed),
                room_leave_modes: Mutex::new(HashMap::new()),
                established_fences: Mutex::new(HashMap::new()),
                lifecycle: OnceLock::new(),
                next_revision: AtomicUsize::new(0),
            })
        }

        fn set_leave_mode(&self, mode: LeaveProjectionMode) {
            *self.leave_mode.lock().expect("leave mode lock") = mode;
        }

        fn set_leave_mode_for_room(&self, room: &BareJid, mode: LeaveProjectionMode) {
            self.room_leave_modes
                .lock()
                .expect("room leave modes lock")
                .insert(room.clone(), mode);
        }

        fn next_commit_coordinates(&self) -> RoomCommittedCoordinates {
            let lifecycle = *self.lifecycle.get_or_init(RoomLifecycleId::generate);
            let revision = self.next_revision.fetch_add(1, Ordering::SeqCst) + 1;
            RoomCommittedCoordinates {
                lifecycle,
                revision: RoomRevision::from_stored(revision as i64).expect("positive revision"),
            }
        }
    }

    impl MucDurableStore for CleanupProjectionStore {
        fn load_room_state_fenced<'a>(
            &'a self,
            room_jid: &'a BareJid,
            fence: &'a RoomClaimFenceContext,
        ) -> MucDurableFuture<'a, Option<DurableRoomState>> {
            let exact = self
                .established_fences
                .lock()
                .expect("fence lock")
                .get(room_jid)
                .cloned();
            let given = fence.clone();
            Box::pin(async move {
                if exact.as_ref() == Some(&given) {
                    Ok(None)
                } else {
                    Err(waddle_xmpp::XmppError::internal(
                        "unexpected room claim fence",
                    ))
                }
            })
        }

        fn commit_room_mutation<'a>(
            &'a self,
            room_jid: &'a BareJid,
            fence: &'a RoomClaimFenceContext,
            intent: waddle_xmpp::muc::RoomDurableMutation,
            _effects: RoomMutationEffects,
        ) -> waddle_xmpp::muc::RoomCommitFuture<'a> {
            let exact = self
                .established_fences
                .lock()
                .expect("fence lock")
                .get(room_jid)
                .cloned();
            let given = fence.clone();
            let leave_mode = self
                .room_leave_modes
                .lock()
                .expect("room leave modes lock")
                .get(room_jid)
                .copied()
                .unwrap_or_else(|| *self.leave_mode.lock().expect("leave mode lock"));
            let coordinates = self.next_commit_coordinates();
            Box::pin(async move {
                if exact.as_ref() != Some(&given) {
                    return Err(RoomCommitError::OwnershipUnavailable);
                }
                match intent {
                    waddle_xmpp::muc::RoomDurableMutation::Projection(
                        waddle_xmpp::muc::durable::RoomProjection::OccupancyLeave { .. },
                    ) => match leave_mode {
                        LeaveProjectionMode::Succeed => Ok(RoomCommitOutcome {
                            coordinates,
                            reservation: None,
                        }),
                        LeaveProjectionMode::OwnershipUnavailable => {
                            Err(RoomCommitError::OwnershipUnavailable)
                        }
                        LeaveProjectionMode::NotOwner => Err(RoomCommitError::NotOwner),
                        LeaveProjectionMode::Hang => {
                            std::future::pending::<Result<RoomCommitOutcome, RoomCommitError>>()
                                .await
                        }
                        LeaveProjectionMode::Delay(delay) => {
                            tokio::time::sleep(delay).await;
                            Ok(RoomCommitOutcome {
                                coordinates,
                                reservation: None,
                            })
                        }
                    },
                    _ => Ok(RoomCommitOutcome {
                        coordinates,
                        reservation: None,
                    }),
                }
            })
        }

        fn establish_claim_fence(&self, room_jid: &BareJid, fence: RoomClaimFenceContext) {
            self.established_fences
                .lock()
                .expect("fence lock")
                .insert(room_jid.clone(), fence);
        }

        fn check_exact_claim_fence<'a>(
            &'a self,
            room_jid: &'a BareJid,
            fence: &'a RoomClaimFenceContext,
        ) -> MucDurableFuture<'a, bool> {
            let exact = self
                .established_fences
                .lock()
                .expect("fence lock")
                .get(room_jid)
                .cloned();
            let given = fence.clone();
            Box::pin(async move { Ok(exact.as_ref() == Some(&given)) })
        }
    }

    fn room_jid(local: &str) -> BareJid {
        format!("{local}@muc.example.com")
            .parse()
            .expect("room jid")
    }

    fn full_jid(value: &str) -> FullJid {
        value.parse().expect("full jid")
    }

    async fn clustered_state_with_store(store: Arc<CleanupProjectionStore>) -> Arc<WebSocketState> {
        let claim_store = Arc::new(InProcessClaimStore::new());
        let node_identity = SharedNodeIdentity::new(NodeIdentity::local());
        let durable_store: Arc<dyn MucDurableStore> = store.clone();
        let state = create_test_websocket_state_with_clustering(
            ClusteringHandles {
                claim_store: Some(claim_store.clone() as Arc<dyn ClaimStore>),
                node_identity: Some(node_identity.clone()),
                muc_durable_store: Some(durable_store.clone()),
                ..ClusteringHandles::default()
            },
            Arc::new(waddle_xmpp::stream_management::InMemorySmSessionRegistry::new()),
        )
        .await;
        state
            .deps
            .protocol
            .room_registry
            .ask(WireClusteringClaims {
                claim_store: claim_store as Arc<dyn ClaimStore>,
                node_identity,
                durable_store: Some(durable_store),
                rollout_backoff: None,
            })
            .await
            .expect("wire clustering claims");
        state
    }

    async fn clustered_state_with_sfu_and_store(
        store: Arc<CleanupProjectionStore>,
        sfu: Arc<RecordingSfu>,
    ) -> Arc<WebSocketState> {
        let claim_store = Arc::new(InProcessClaimStore::new());
        let node_identity = SharedNodeIdentity::new(NodeIdentity::local());
        let durable_store: Arc<dyn MucDurableStore> = store.clone();
        let state = create_test_websocket_state_with_sfu_and_clustering(
            sfu,
            ClusteringHandles {
                claim_store: Some(claim_store.clone() as Arc<dyn ClaimStore>),
                node_identity: Some(node_identity.clone()),
                muc_durable_store: Some(durable_store.clone()),
                ..ClusteringHandles::default()
            },
        )
        .await;
        state
            .deps
            .protocol
            .room_registry
            .ask(WireClusteringClaims {
                claim_store: claim_store as Arc<dyn ClaimStore>,
                node_identity,
                durable_store: Some(durable_store),
                rollout_backoff: None,
            })
            .await
            .expect("wire clustering claims");
        state
    }

    async fn join_member(room_actor: &ActorRef<RoomActor>, jid: &FullJid, nick: &str) {
        room_actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: jid.clone(),
                nick: nick.to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision: 0,
                session: waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint(),
            })
            .await
            .expect("join occupant");
    }

    async fn join_member_with_generation(
        room_actor: &ActorRef<RoomActor>,
        jid: &FullJid,
        nick: &str,
        session: waddle_xmpp::muc::room_actor::OccupancySessionGeneration,
    ) {
        let admission_revision = room_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot before join")
            .admission_revision;
        room_actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: jid.clone(),
                nick: nick.to_string(),
                affiliation_grant: JoinAffiliationGrant::Resolver(Affiliation::Member),
                local_domain: "example.com".to_string(),
                admission_revision,
                session,
            })
            .await
            .expect("join occupant with generation");
    }

    async fn cleanup_muc_presence_for_jid(
        state: &WebSocketState,
        jid: &FullJid,
    ) -> MucCleanupOutcome {
        super::cleanup_muc_presence_for_jid(state, jid, LeaveSessionSelector::Any).await
    }

    /// Registry ownership cannot decide which occupancy a terminal stream owes.
    #[tokio::test]
    async fn terminal_non_owned_cleanup_sweeps_only_its_occupancy_generation() {
        for (superseded, resumable, recovery, stale_owner, live_fence) in [
            (true, false, false, false, false),
            (false, false, false, false, false),
            (false, false, false, true, false),
            (false, true, false, false, true),
            (false, true, false, true, true),
            (false, true, false, false, false),
            (true, true, true, false, false),
        ] {
            let state = create_test_websocket_state().await;
            let jid = full_jid("alice@example.com/web");
            let mut conn = WsConnState::new();
            conn.phase = ConnectionPhase::ready(jid.clone(), resumable);
            if resumable {
                conn.sm_state
                    .enable("failed-resumed-stream".to_owned(), true, Some(300));
            }
            if recovery {
                conn.begin_terminal_sm_recovery();
            }
            // A failed post-resume remote registration leaves this unset;
            // an ownership race retains a token that no longer owns the slot.
            if stale_owner {
                conn.registry_owner =
                    Some(waddle_xmpp::registry::LocalConnectionBindingId::fresh());
            }
            if live_fence {
                drop(
                    state
                        .deps
                        .protocol
                        .sm_session_registry
                        .ensure_session_claim("failed-resumed-stream")
                        .await
                        .expect("establish the live stream management fence"),
                );
            }
            let old_room = room_jid("terminal-old");
            let replacement_room = room_jid("terminal-replacement");
            let replacement = waddle_xmpp_core::OccupancySessionGeneration::mint();
            let mut actors = Vec::new();
            for (room, generation) in [
                (old_room, conn.occupancy_session),
                (replacement_room, replacement),
            ] {
                let actor = state
                    .deps
                    .protocol
                    .room_registry
                    .ask(CreateRoom {
                        room_jid: room,
                        waddle_id: "w".to_owned(),
                        channel_id: "c".to_owned(),
                        config: RoomConfig::default(),
                    })
                    .await
                    .expect("create room");
                join_member_with_generation(&actor, &jid, "alice", generation).await;
                actors.push(actor);
            }
            let (_tx, mut rx) = mpsc::channel(1);
            let _ = cleanup_connection_shutdown(&state, &mut rx, &mut conn, superseded).await;
            assert_eq!(
                actors[0].ask(GetSnapshot).await.expect("read the old room after terminal cleanup").room.session_generation(&jid),
                None,
                "old room must be swept: superseded={superseded}, resumable={resumable}, recovery={recovery}"
            );
            assert_eq!(
                actors[1]
                    .ask(GetSnapshot)
                    .await
                    .expect("read the replacement room after terminal cleanup")
                    .room
                    .session_generation(&jid),
                Some(replacement),
                "same-FullJID replacement must survive terminal cleanup"
            );
        }
    }

    #[tokio::test]
    async fn healthy_resumable_detach_preserves_occupancy() {
        let state = create_test_websocket_state().await;
        let jid = full_jid("alice@example.com/web");
        let mut conn = WsConnState::new();
        conn.phase = ConnectionPhase::ready(jid.clone(), false);
        conn.authenticated_session =
            Some(super::super::tests::create_test_session(&state, "alice").await);
        let (tx, mut rx) = mpsc::channel(1);
        conn.registry_owner = Some(
            state
                .deps
                .protocol
                .connection_registry
                .register(jid.clone(), tx),
        );
        conn.sm_state
            .enable("healthy-muc-detach".to_owned(), true, Some(300));
        state
            .deps
            .protocol
            .ingress
            .enroll_stream(&waddle_xmpp::pending_delivery::SmSessionId::new(
                "healthy-muc-detach",
            ))
            .await
            .expect("enroll the healthy detachable stream");
        let authority = state
            .deps
            .protocol
            .sm_session_registry
            .ensure_session_claim("healthy-muc-detach")
            .await
            .expect("establish the healthy stream session claim");
        conn.sm_ingress_fence = state
            .deps
            .protocol
            .sm_session_registry
            .current_sm_claim_fence("healthy-muc-detach");
        drop(authority);
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid("healthy-detach"),
                waddle_id: "w".to_owned(),
                channel_id: "c".to_owned(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create the healthy detach test room");
        join_member_with_generation(&actor, &jid, "alice", conn.occupancy_session).await;
        assert_eq!(
            cleanup_connection_shutdown(&state, &mut rx, &mut conn, false).await,
            ConnectionShutdownOutcome::Detached
        );
        assert_eq!(
            actor
                .ask(GetSnapshot)
                .await
                .expect("read occupancy after resumable detach")
                .room
                .session_generation(&jid),
            Some(conn.occupancy_session)
        );
    }

    #[tokio::test]
    async fn ownership_lost_after_detach_store_sweeps_only_displaced_sessions() {
        for resumed in [false, true] {
            let state = create_test_websocket_state().await;
            let jid = full_jid("alice@example.com/web");
            let mut conn = WsConnState::new();
            conn.phase = ConnectionPhase::ready(jid.clone(), false);
            conn.authenticated_session =
                Some(super::super::tests::create_test_session(&state, "alice").await);
            let (tx, mut rx) = mpsc::channel(1);
            conn.registry_owner = Some(
                state
                    .deps
                    .protocol
                    .connection_registry
                    .register(jid.clone(), tx),
            );
            conn.sm_state
                .enable("detach-ownership-race".to_owned(), true, Some(300));
            state
                .deps
                .protocol
                .ingress
                .enroll_stream(&waddle_xmpp::pending_delivery::SmSessionId::new(
                    "detach-ownership-race",
                ))
                .await
                .expect("enroll the stream for the detach ownership race");
            let authority = state
                .deps
                .protocol
                .sm_session_registry
                .ensure_session_claim("detach-ownership-race")
                .await
                .expect("establish the detach race session claim");
            conn.sm_ingress_fence = state
                .deps
                .protocol
                .sm_session_registry
                .current_sm_claim_fence("detach-ownership-race");
            drop(authority);
            let actor = state
                .deps
                .protocol
                .room_registry
                .ask(CreateRoom {
                    room_jid: room_jid("detach-race"),
                    waddle_id: "w".to_owned(),
                    channel_id: "c".to_owned(),
                    config: RoomConfig::default(),
                })
                .await
                .expect("create the detach ownership race room");
            let generation = conn.occupancy_session;
            join_member_with_generation(&actor, &jid, "alice", generation).await;
            let reached = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let task_state = state.clone();
            let gate = (reached.clone(), release.clone());
            let task = tokio::spawn(POST_DETACH_STORE_GATE.scope(gate, async move {
                cleanup_connection_shutdown(&task_state, &mut rx, &mut conn, false).await
            }));
            tokio::time::timeout(Duration::from_secs(5), reached.notified())
                .await
                .expect("detach reached stored snapshot");
            // Hold the actual resume claim, so displacement must return None.
            let claimed = if resumed {
                Some(
                    state
                        .deps
                        .protocol
                        .sm_session_registry
                        .claim_session("detach-ownership-race")
                        .await
                        .expect("claim the stored session for resumption")
                        .expect("resuming snapshot"),
                )
            } else {
                None
            };
            let (replacement_tx, _replacement_rx) = mpsc::channel(1);
            let replacement_owner = state
                .deps
                .protocol
                .connection_registry
                .register(jid.clone(), replacement_tx);
            release.notify_one();
            assert_eq!(
                task.await
                    .expect("shutdown task completes after ownership displacement"),
                ConnectionShutdownOutcome::NotPersisted
            );
            assert!(state
                .deps
                .protocol
                .connection_registry
                .entry_if_owner(&jid, &replacement_owner)
                .is_some());
            assert_eq!(
                actor
                    .ask(GetSnapshot)
                    .await
                    .expect("read occupancy after detach ownership displacement")
                    .room
                    .session_generation(&jid),
                resumed.then_some(generation)
            );
            drop(claimed);
        }
    }

    #[tokio::test]
    async fn terminal_sweep_meters_superseded_and_absent_occupancies() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let jid = full_jid("alice@example.com/web");
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid("cleanup-metrics"),
                waddle_id: "w".to_owned(),
                channel_id: "c".to_owned(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create the cleanup metrics test room");
        join_member(&actor, &jid, "alice").await;
        let mut conn = WsConnState::new();
        conn.phase = ConnectionPhase::ready(jid.clone(), false);
        let (_tx, mut rx) = mpsc::channel(1);
        let _ = cleanup_connection_shutdown(&state, &mut rx, &mut conn, true).await;
        assert!(
            metrics
                .counter_sum("muc.cleanup.superseded", &[])
                .unwrap_or_default()
                >= 1
        );
        conn.phase = ConnectionPhase::ready(full_jid("absent@example.com/web"), false);
        let _ = cleanup_connection_shutdown(&state, &mut rx, &mut conn, true).await;
        assert!(
            metrics
                .counter_sum("muc.cleanup.not_occupant", &[])
                .unwrap_or_default()
                >= 1
        );
    }

    /// #1814 (Greptile on #1803): a sweep whose per-ROOM leave could not
    /// complete retains a `RoomDeparture`, and the local-departure janitor —
    /// not the sweep — is what finally unseats the occupancy and tells the
    /// remaining occupants. The retained item therefore has to carry WHY, or
    /// the delayed §7.14 broadcast silently drops XEP-0045
    /// `#service-error-kick`'s status 333 that the inline path emits.
    ///
    /// Drives the whole path: a ghost-eviction sweep whose room leave defers,
    /// then the janitor's replay, and asserts the exact status codes the
    /// remaining occupant sees.
    async fn assert_deferred_sweep_replay_carries(
        room_name: &str,
        removal: MucRemovalCause,
        expected_codes: Vec<String>,
    ) {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid(room_name);
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let ghost = full_jid("ghost@example.com/web");
        let watcher = full_jid("watcher@example.com/phone");
        join_member(&room_actor, &ghost, "ghost").await;
        join_member(&room_actor, &watcher, "watcher").await;
        let (watcher_tx, mut watcher_rx) = mpsc::channel(8);
        register_test_connection(state.as_ref(), &watcher, watcher_tx).await;
        while watcher_rx.try_recv().is_ok() {}

        // The room's leave projection cannot commit: the actor answers
        // `Deferred` and the sweep retains the departure instead.
        store.set_leave_mode(LeaveProjectionMode::OwnershipUnavailable);
        assert_eq!(
            sweep_abandoned_muc_occupancy(
                state.as_ref(),
                &ghost,
                LeaveSessionSelector::Any,
                removal,
            )
            .await,
            MucCleanupOutcome::Failed
        );
        assert!(
            watcher_rx.try_recv().is_err(),
            "a deferred leave broadcasts nothing yet"
        );

        let retained = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(retained.len(), 1, "one deferred room departure is retained");
        let LocalDepartureItem::RoomDeparture {
            removal: retained_removal,
            ..
        } = &retained[0].item
        else {
            panic!(
                "expected a retained room departure, got {:?}",
                retained[0].item
            );
        };
        assert_eq!(
            *retained_removal, removal,
            "the retained retry must remember why the occupancy is being removed"
        );

        // Hand the item back to the inventory exactly as it was retained and
        // let the janitor drive the replay against a healthy store.
        state
            .deps
            .protocol
            .pending_local_muc_departures
            .record(retained[0].item.clone());
        store.set_leave_mode(LeaveProjectionMode::Succeed);
        crate::server::session_janitors::run_local_muc_departure_sweep(state.as_ref()).await;

        let unavailable = std::iter::from_fn(|| watcher_rx.try_recv().ok())
            .find_map(|outbound| match outbound.stanza {
                Stanza::Presence(presence)
                    if presence.type_ == xmpp_parsers::presence::Type::Unavailable =>
                {
                    Some(presence)
                }
                _ => None,
            })
            .expect("the janitor replay tells the remaining occupant");
        let x = unavailable
            .payloads
            .iter()
            .find(|payload| payload.is("x", waddle_xmpp::muc::presence::NS_MUC_USER))
            .expect("muc#user payload");
        let codes: Vec<String> = x
            .children()
            .filter(|child| child.is("status", waddle_xmpp::muc::presence::NS_MUC_USER))
            .filter_map(|child| child.attr("code").map(str::to_owned))
            .collect();
        assert_eq!(
            codes, expected_codes,
            "a delayed replay must emit the same XEP-0045 status codes the inline sweep would"
        );
    }

    #[tokio::test]
    async fn deferred_ghost_eviction_replays_with_status_333() {
        assert_deferred_sweep_replay_carries(
            "deferred-ghost",
            MucRemovalCause::TechnicalProblem,
            vec!["333".to_owned()],
        )
        .await;
    }

    #[tokio::test]
    async fn deferred_ordinary_disconnect_replays_without_a_removal_status() {
        assert_deferred_sweep_replay_carries(
            "deferred-disconnect",
            MucRemovalCause::Voluntary,
            Vec::new(),
        )
        .await;
    }

    /// The other retention path into the same replay: the leave ask itself
    /// never answers, so the sweep retains a `RoomDeparture` from its
    /// `LeaveAskFailure::Timeout` arm. That arm must preserve the cause too.
    async fn assert_timed_out_sweep_retains(room_name: &str, removal: MucRemovalCause) {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid(room_name);
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let ghost = full_jid("ghost@example.com/web");
        join_member(&room_actor, &ghost, "ghost").await;
        // The projection never completes, so the whole ask outruns
        // `LEAVE_ASK_TIMEOUT` and the sweep takes its timeout arm.
        store.set_leave_mode(LeaveProjectionMode::Hang);
        assert_eq!(
            sweep_abandoned_muc_occupancy(
                state.as_ref(),
                &ghost,
                LeaveSessionSelector::Any,
                removal,
            )
            .await,
            MucCleanupOutcome::Failed
        );
        let retained = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(retained.len(), 1, "the timed-out departure is retained");
        let LocalDepartureItem::RoomDeparture {
            removal: retained_removal,
            ..
        } = &retained[0].item
        else {
            panic!(
                "expected a retained room departure, got {:?}",
                retained[0].item
            );
        };
        assert_eq!(
            *retained_removal, removal,
            "the timeout arm must remember why the occupancy is being removed"
        );
    }

    #[tokio::test]
    async fn timed_out_ghost_eviction_retains_the_service_removal_cause() {
        assert_timed_out_sweep_retains("timeout-ghost", MucRemovalCause::TechnicalProblem).await;
    }

    #[tokio::test]
    async fn timed_out_ordinary_disconnect_retains_the_voluntary_cause() {
        assert_timed_out_sweep_retains("timeout-disconnect", MucRemovalCause::Voluntary).await;
    }

    #[tokio::test]
    async fn disconnect_cleanup_deferred_leave_records_room_departure_and_does_not_broadcast() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid("disconnect-deferred");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let bob = full_jid("bob@example.com/phone");
        join_member(&room_actor, &alice, "alice").await;
        join_member(&room_actor, &bob, "bob").await;

        let (bob_tx, mut bob_rx) = mpsc::channel(8);
        register_test_connection(state.as_ref(), &bob, bob_tx).await;
        let watermark = snapshot_room(state.as_ref(), &room_jid)
            .await
            .occupancy_revision;

        store.set_leave_mode(LeaveProjectionMode::OwnershipUnavailable);
        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &alice).await,
            MucCleanupOutcome::Failed
        );

        let due = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(due.len(), 1, "one deferred room departure is retained");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), bob_rx.recv())
                .await
                .is_err()
        );
        match &due[0].item {
            LocalDepartureItem::RoomDeparture {
                room,
                jid,
                cause,
                selector,
                ..
            } => {
                assert_eq!(room, &room_jid);
                assert_eq!(jid, &alice);
                assert_eq!(*cause, OccupancyLeaveCause::Disconnect);
                assert_eq!(
                    *selector,
                    LeaveSessionSelector::JoinedAtOrBefore(
                        waddle_xmpp::muc::room_actor::OccupancyWatermark::from_revision(watermark)
                    )
                );
            }
            other => panic!("expected retained room departure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_cleanup_enumeration_failure_records_full_jid_sweep() {
        let state = create_test_websocket_state().await;
        state.deps.protocol.room_registry.kill();
        state.deps.protocol.room_registry.wait_for_shutdown().await;

        let jid = full_jid("alice@example.com/web");
        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &jid).await,
            MucCleanupOutcome::Failed
        );

        let due = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(due.len(), 1);
        assert!(
            matches!(
                &due[0].item,
                LocalDepartureItem::FullJidSweep { jid: sweep_jid, .. } if sweep_jid == &jid
            ),
            "enumeration failure retains a full-JID sweep: {:?}",
            due[0].item
        );
    }

    /// #1803: the ghost eviction is a fresh pass, so a registry that cannot
    /// enumerate the rooms must leave the janitor a full-JID sweep to retry.
    /// The janitor-redrive entry point would retain nothing here.
    #[tokio::test]
    async fn abandoned_occupancy_sweep_enumeration_failure_records_full_jid_sweep() {
        let state = create_test_websocket_state().await;
        state.deps.protocol.room_registry.kill();
        state.deps.protocol.room_registry.wait_for_shutdown().await;

        let jid = full_jid("ghost@example.com/web");
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        assert_eq!(
            sweep_abandoned_muc_occupancy(
                state.as_ref(),
                &jid,
                LeaveSessionSelector::Generation(generation),
                MucRemovalCause::TechnicalProblem,
            )
            .await,
            MucCleanupOutcome::Failed
        );

        let due = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(due.len(), 1, "the failed eviction is retained for retry");
        assert!(
            matches!(
                &due[0].item,
                LocalDepartureItem::FullJidSweep { jid: sweep_jid, .. } if sweep_jid == &jid
            ),
            "enumeration failure retains a full-JID sweep: {:?}",
            due[0].item
        );
    }

    #[tokio::test]
    async fn disconnect_cleanup_room_sealed_records_confirm_retired() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid("disconnect-sealed");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        join_member(&room_actor, &alice, "alice").await;

        store.set_leave_mode(LeaveProjectionMode::NotOwner);
        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &alice).await,
            MucCleanupOutcome::Failed
        );

        let due = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(due.len(), 1, "sealed actor responsibility is retained");
        match &due[0].item {
            LocalDepartureItem::ConfirmRetired {
                room,
                jid,
                actor,
                cause,
                selector,
                ..
            } => {
                assert_eq!(room, &room_jid);
                assert_eq!(jid, &alice);
                assert_eq!(*actor, room_actor.id());
                assert_eq!(*cause, OccupancyLeaveCause::Disconnect);
                assert_eq!(*selector, LeaveSessionSelector::Any);
            }
            other => panic!("expected confirm-retired item, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_cleanup_room_sealed_still_unregisters_sfu_participant() {
        let store = CleanupProjectionStore::new();
        let recorder = Arc::new(RecordingSfu::default());
        let state = clustered_state_with_sfu_and_store(store.clone(), recorder.clone()).await;
        let room_jid = room_jid("disconnect-sealed-sfu");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        join_member(&room_actor, &alice, "alice").await;
        store.set_leave_mode(LeaveProjectionMode::NotOwner);

        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &alice).await,
            MucCleanupOutcome::Failed
        );
        assert_eq!(
            recorder.snapshot().len(),
            1,
            "the first attempt unregisters SFU"
        );
        assert_eq!(state.deps.protocol.pending_local_muc_departures.len(), 1);
    }

    /// A registration restored without a generation (webhook after a restart)
    /// is torn down when the room confirms the session's departure.
    #[tokio::test]
    async fn confirmed_disconnect_cleanup_tears_down_an_unbound_sfu_registration() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid = room_jid("unbound-confirmed");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        join_member_with_generation(&room_actor, &alice, "alice", generation).await;
        let call_id = waddle_sfu::CallId::try_new(room_jid.to_string()).expect("call id");
        let identity = waddle_sfu::Identity::from_jid(alice.clone());
        recorder.register_call_participant(&call_id, &identity);

        assert!(
            cleanup_muc_presence_with_origin(
                state.as_ref(),
                &alice,
                LeaveSessionSelector::Generation(generation),
                None,
                LocalSweep {
                    remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                    recording: SweepFailureRecording::RecordSweep,
                    scope: LocalRoomSweepScope::EveryRoom,
                    removal: MucRemovalCause::Voluntary,
                },
            )
            .await
        );
        assert!(
            !recorder.has_call_participant(&call_id, &identity),
            "the room confirmed the departure, so the unbound registration is torn down"
        );
    }

    /// The same unbound registration survives a stale cleanup the room answers
    /// `Superseded`: it may belong to the restored live replacement.
    #[tokio::test]
    async fn superseded_disconnect_cleanup_keeps_an_unbound_sfu_registration() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid = room_jid("unbound-superseded");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let first_generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        let second_generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        join_member_with_generation(&room_actor, &alice, "alice", first_generation).await;
        join_member_with_generation(&room_actor, &alice, "alice", second_generation).await;
        let call_id = waddle_sfu::CallId::try_new(room_jid.to_string()).expect("call id");
        let identity = waddle_sfu::Identity::from_jid(alice.clone());
        recorder.register_call_participant(&call_id, &identity);

        assert!(
            cleanup_muc_presence_with_origin(
                state.as_ref(),
                &alice,
                LeaveSessionSelector::Generation(first_generation),
                None,
                LocalSweep {
                    remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                    recording: SweepFailureRecording::RecordSweep,
                    scope: LocalRoomSweepScope::EveryRoom,
                    removal: MucRemovalCause::Voluntary,
                },
            )
            .await
        );
        assert!(
            recorder.has_call_participant(&call_id, &identity),
            "a superseded cleanup must not delete a restored (unbound) registration"
        );
        let snapshot = room_actor.ask(GetSnapshot).await.expect("snapshot");
        assert_eq!(
            snapshot.room.session_generation(&alice),
            Some(second_generation)
        );
    }

    #[tokio::test]
    async fn generation_scoped_disconnect_cleanup_keeps_a_same_full_jid_replacement_and_its_sfu_registration(
    ) {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid = room_jid("generation-replacement");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let first_generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        let second_generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        join_member_with_generation(&room_actor, &alice, "alice", first_generation).await;

        let call_id = waddle_sfu::CallId::try_new(room_jid.to_string()).expect("call id");
        let identity = waddle_sfu::Identity::from_jid(alice.clone());
        recorder.register_call_participant_with_session(
            &call_id,
            &identity,
            &waddle_sfu::SessionBinding::try_new("muji-g1").expect("sid"),
            first_generation,
        );

        join_member_with_generation(&room_actor, &alice, "alice", second_generation).await;
        recorder.register_call_participant_with_session(
            &call_id,
            &identity,
            &waddle_sfu::SessionBinding::try_new("muji-g2").expect("sid"),
            second_generation,
        );

        assert!(
            cleanup_muc_presence_with_origin(
                state.as_ref(),
                &alice,
                LeaveSessionSelector::Generation(first_generation),
                None,
                LocalSweep {
                    remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                    recording: SweepFailureRecording::RecordSweep,
                    scope: LocalRoomSweepScope::EveryRoom,
                    removal: MucRemovalCause::Voluntary,
                },
            )
            .await
        );

        let snapshot = room_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after cleanup");
        assert!(
            snapshot.room.find_occupant_by_real_jid(&alice).is_some(),
            "the replacement occupant must remain in the room"
        );
        assert!(
            recorder.has_call_participant(&call_id, &identity),
            "generation-scoped teardown must not remove the replacement SFU registration"
        );
    }

    #[tokio::test]
    async fn generation_scoped_disconnect_cleanup_without_a_replacement_evicts_and_unregisters() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room_jid = room_jid("generation-evict");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        join_member_with_generation(&room_actor, &alice, "alice", generation).await;

        let call_id = waddle_sfu::CallId::try_new(room_jid.to_string()).expect("call id");
        let identity = waddle_sfu::Identity::from_jid(alice.clone());
        recorder.register_call_participant_with_session(
            &call_id,
            &identity,
            &waddle_sfu::SessionBinding::try_new("muji-live").expect("sid"),
            generation,
        );

        assert!(
            cleanup_muc_presence_with_origin(
                state.as_ref(),
                &alice,
                LeaveSessionSelector::Generation(generation),
                None,
                LocalSweep {
                    remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                    recording: SweepFailureRecording::RecordSweep,
                    scope: LocalRoomSweepScope::EveryRoom,
                    removal: MucRemovalCause::Voluntary,
                },
            )
            .await
        );

        let snapshot = room_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after cleanup");
        assert!(
            snapshot.room.find_occupant_by_real_jid(&alice).is_none(),
            "the generation-matched occupant must be evicted"
        );
        assert!(
            !recorder.has_call_participant(&call_id, &identity),
            "generation-scoped teardown must remove the matching SFU registration"
        );
    }

    #[tokio::test]
    async fn generation_scoped_failed_cleanup_unbinds_the_matching_sfu_participant() {
        let store = CleanupProjectionStore::new();
        let recorder = Arc::new(RecordingSfu::default());
        let state = clustered_state_with_sfu_and_store(store.clone(), recorder.clone()).await;
        let room_jid = room_jid("generation-failed-ask");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let first_generation = waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();
        join_member_with_generation(&room_actor, &alice, "alice", first_generation).await;

        let call_id = waddle_sfu::CallId::try_new(room_jid.to_string()).expect("call id");
        let identity = waddle_sfu::Identity::from_jid(alice.clone());
        recorder.register_call_participant_with_session(
            &call_id,
            &identity,
            &waddle_sfu::SessionBinding::try_new("muji-g1").expect("sid"),
            first_generation,
        );
        store.set_leave_mode(LeaveProjectionMode::NotOwner);

        assert!(
            !cleanup_muc_presence_with_origin(
                state.as_ref(),
                &alice,
                LeaveSessionSelector::Generation(first_generation),
                None,
                LocalSweep {
                    remote_retry: RemoteCleanupRetryPolicy::RespectBackoff,
                    attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                    recording: SweepFailureRecording::RecordSweep,
                    scope: LocalRoomSweepScope::EveryRoom,
                    removal: MucRemovalCause::Voluntary,
                },
            )
            .await
        );

        let snapshot = room_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after failed cleanup");
        assert!(
            snapshot.room.find_occupant_by_real_jid(&alice).is_some(),
            "the sealed actor keeps the occupant after the failed ask"
        );
        assert!(
            !recorder.has_call_participant(&call_id, &identity),
            "ask failure must still tear down the matching SFU registration"
        );
    }

    #[cfg(feature = "clustering")]
    #[tokio::test]
    async fn redriven_remote_membership_cleanup_does_not_evict_a_local_replacement() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store).await;
        let room_jid = room_jid("remote-redrive-local-replacement");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let replacement_generation =
            waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();

        state.deps.protocol.remote_muc_memberships.record_join(
            &alice,
            &room_jid,
            "alice",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        join_member_with_generation(&room_actor, &alice, "alice", replacement_generation).await;

        assert_eq!(
            redrive_remote_muc_cleanup(state.as_ref(), &alice, MembershipGenerationFilter::Any)
                .await,
            MucCleanupOutcome::Failed,
            "the fixture has no relay bridge, so the remote responsibility stays retained"
        );

        let snapshot = room_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after redrive");
        assert_eq!(
            snapshot.room.session_generation(&alice),
            Some(replacement_generation),
            "the redriven remote cleanup must not evict the newer local replacement"
        );
        assert!(
            snapshot.room.find_occupant_by_real_jid(&alice).is_some(),
            "the replacement occupant must remain in the room"
        );
    }

    /// Node A retains alice's old-generation membership for remote room X;
    /// the replacement (same full JID, new generation, possibly bound on
    /// another node) occupies a DIFFERENT local room Y. The membership
    /// redrive has no connection behind it, so Y is not its responsibility:
    /// it must never sweep Y with an `Any` leave.
    #[cfg(feature = "clustering")]
    #[tokio::test]
    async fn redriven_remote_membership_cleanup_never_sweeps_rooms_without_a_snapshot() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store).await;
        let remote_room = room_jid("remote-redrive-two-rooms-x");
        let other_room = room_jid("remote-redrive-two-rooms-y");
        let other_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: other_room.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let replacement_generation =
            waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();

        state.deps.protocol.remote_muc_memberships.record_join(
            &alice,
            &remote_room,
            "alice",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        join_member_with_generation(&other_actor, &alice, "alice", replacement_generation).await;

        assert_eq!(
            redrive_remote_muc_cleanup(state.as_ref(), &alice, MembershipGenerationFilter::Any)
                .await,
            MucCleanupOutcome::Failed,
            "the fixture has no relay bridge, so the remote responsibility stays retained"
        );

        let snapshot = other_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after redrive");
        assert_eq!(
            snapshot.room.session_generation(&alice),
            Some(replacement_generation),
            "a room without a membership snapshot is never swept by the redrive"
        );
        assert_eq!(snapshot.room.occupant_count(), 1);
    }

    #[cfg(feature = "clustering")]
    #[tokio::test]
    async fn redriven_remote_membership_cleanup_preserves_unselected_generation() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store).await;
        let remote_room = room_jid("remote-redrive-two-rooms-x");
        let other_room = room_jid("remote-redrive-two-rooms-y");
        let other_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: other_room.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        let replacement_generation =
            waddle_xmpp::muc::room_actor::OccupancySessionGeneration::mint();

        let old_generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        state.deps.protocol.remote_muc_memberships.record_join(
            &alice,
            &remote_room,
            "alice",
            old_generation,
        );
        state.deps.protocol.remote_muc_memberships.record_join(
            &alice,
            &other_room,
            "alice",
            replacement_generation,
        );
        join_member_with_generation(&other_actor, &alice, "alice", replacement_generation).await;

        assert_eq!(
            redrive_remote_muc_cleanup(
                state.as_ref(),
                &alice,
                MembershipGenerationFilter::Only(old_generation)
            )
            .await,
            MucCleanupOutcome::Failed,
            "the fixture has no relay bridge, so the remote responsibility stays retained"
        );

        let snapshot = other_actor
            .ask(GetSnapshot)
            .await
            .expect("snapshot after redrive");
        assert_eq!(
            snapshot.room.session_generation(&alice),
            Some(replacement_generation),
            "a resumable generation excluded by candidate selection must not be swept"
        );
        assert_eq!(snapshot.room.occupant_count(), 1);
    }

    #[cfg(feature = "clustering")]
    #[tokio::test]
    async fn redriven_remote_membership_cleanup_failure_does_not_reconstruct_any_sweep() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store).await;
        let alice = full_jid("alice@example.com/web");
        let room_jid = room_jid("remote-redrive-no-any-sweep");

        let occupant_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        state.deps.protocol.remote_muc_memberships.record_join(
            &alice,
            &room_jid,
            "alice",
            occupant_session,
        );
        state.deps.protocol.room_registry.kill();
        state.deps.protocol.room_registry.wait_for_shutdown().await;

        assert_eq!(
            redrive_remote_muc_cleanup(state.as_ref(), &alice, MembershipGenerationFilter::Any)
                .await,
            MucCleanupOutcome::Failed
        );
        let retained = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(std::time::Instant::now() + std::time::Duration::from_secs(1));
        assert_eq!(retained.len(), 1);
        assert!(matches!(
            &retained[0].item,
            LocalDepartureItem::RoomDeparture {
                room,
                jid,
                selector: LeaveSessionSelector::Generation(generation),
                ..
            } if room == &room_jid && jid == &alice && generation == &occupant_session
        ));
    }

    #[tokio::test]
    async fn suppressed_leave_is_acknowledged_and_leaves_no_receipt() {
        let state = create_test_websocket_state().await;
        let room_jid = room_jid("disconnect-suppressed-ack");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create store-less room");
        let alice = full_jid("alice@example.com/web");
        join_member(&room_actor, &alice, "alice").await;
        room_actor
            .ask(waddle_xmpp::muc::room_actor::SealForDestroy {
                attempt: waddle_xmpp::muc::DestroyAttemptId::generate(),
            })
            .await
            .expect("seal room for destroy");

        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &alice).await,
            MucCleanupOutcome::Completed
        );
        // The acknowledgement is delivered by a detached task after the
        // cleanup returned: wait for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let receipts = room_actor
                .ask(GetSnapshot)
                .await
                .expect("snapshot after suppressed cleanup")
                .departures
                .receipts
                .len();
            if receipts == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "disconnect cleanup acknowledges the suppressed receipt"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn disconnect_cleanup_mailbox_saturation_retains_departure_and_continues() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let first_room = room_jid("disconnect-timeout-first");
        let second_room = room_jid("disconnect-timeout-second");
        let first_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: first_room.clone(),
                waddle_id: "w-first".to_string(),
                channel_id: "c-first".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create first room");
        let second_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: second_room.clone(),
                waddle_id: "w-second".to_string(),
                channel_id: "c-second".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create second room");
        let alice = full_jid("alice@example.com/web");
        let bob = full_jid("bob@example.com/phone");
        join_member(&first_actor, &alice, "alice").await;
        join_member(&first_actor, &bob, "bob").await;
        join_member(&second_actor, &alice, "alice").await;
        join_member(&second_actor, &bob, "bob").await;
        // `ListRooms` exposes the exact HashMap iteration order that cleanup
        // will use. Hang that first room so the second one proves the loop
        // continues after the five-second ask timeout.
        let room_order = state
            .deps
            .protocol
            .room_registry
            .ask(ListRooms)
            .await
            .expect("list rooms");
        assert_eq!(room_order.len(), 2, "both test rooms must be listed");
        let hanging_room = room_order[0].clone();
        let succeeding_room = room_order[1].clone();
        store.set_leave_mode_for_room(&hanging_room, LeaveProjectionMode::Hang);
        let hanging_actor = if hanging_room == first_room {
            first_actor.clone()
        } else {
            second_actor.clone()
        };

        let wedging_leave = tokio::spawn({
            let actor = hanging_actor.clone();
            let alice = alice.clone();
            async move {
                actor
                    .ask(LeaveByRealJid {
                        sender_jid: alice,
                        cause: OccupancyLeaveCause::Disconnect,
                        session: LeaveSessionSelector::Any,
                        attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                        origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
                    })
                    .mailbox_timeout(Duration::from_secs(30))
                    .reply_timeout(Duration::from_secs(30))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut mailbox_fillers = Vec::new();
        for _ in 0..80 {
            let actor = hanging_actor.clone();
            let alice = alice.clone();
            mailbox_fillers.push(tokio::spawn(async move {
                actor
                    .ask(LeaveByRealJid {
                        sender_jid: alice,
                        cause: OccupancyLeaveCause::Disconnect,
                        session: LeaveSessionSelector::Any,
                        attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                        origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
                    })
                    .mailbox_timeout(Duration::from_secs(30))
                    .reply_timeout(Duration::from_secs(30))
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(
            cleanup_muc_presence_for_jid(state.as_ref(), &alice).await,
            MucCleanupOutcome::Failed
        );

        let retained = state
            .deps
            .protocol
            .pending_local_muc_departures
            .take_due(Instant::now());
        assert_eq!(
            retained.len(),
            1,
            "the mailbox-saturated room must be retained for retry"
        );
        assert!(matches!(
            &retained[0].item,
            LocalDepartureItem::RoomDeparture {
                room,
                jid,
                cause: OccupancyLeaveCause::Disconnect,
                selector: LeaveSessionSelector::Any,
                ..
            } if room == &hanging_room && jid == &alice
        ));
        assert!(
            (if succeeding_room == first_room {
                &first_actor
            } else {
                &second_actor
            })
            .ask(GetSnapshot)
            .await
            .expect("succeeding room snapshot")
            .room
            .find_occupant_by_real_jid(&alice)
            .is_none(),
            "a saturated mailbox in one room must not block cleanup of another room"
        );

        hanging_actor.kill();
        wedging_leave.abort();
        for handle in mailbox_fillers {
            handle.abort();
        }
    }

    #[tokio::test]
    async fn ask_leave_bounded_applies_one_deadline_to_mailbox_and_reply() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid("ask-leave-bounded-deadline");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        store.set_leave_mode(LeaveProjectionMode::Delay(Duration::from_secs(3)));

        let mut occupants = Vec::new();
        for index in 0..66_u32 {
            let jid = full_jid(&format!("user{index}@example.com/web"));
            join_member(&room_actor, &jid, &format!("user{index}")).await;
            occupants.push(jid);
        }

        let wedging_leave = tokio::spawn({
            let actor = room_actor.clone();
            let sender_jid = occupants[0].clone();
            async move {
                actor
                    .ask(LeaveByRealJid {
                        sender_jid,
                        cause: OccupancyLeaveCause::Disconnect,
                        session: LeaveSessionSelector::Any,
                        attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                        origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
                    })
                    .mailbox_timeout(Duration::from_secs(30))
                    .reply_timeout(Duration::from_secs(30))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut mailbox_fillers = Vec::new();
        for sender_jid in occupants.iter().skip(1).take(64).cloned() {
            let actor = room_actor.clone();
            mailbox_fillers.push(tokio::spawn(async move {
                actor
                    .ask(LeaveByRealJid {
                        sender_jid,
                        cause: OccupancyLeaveCause::Disconnect,
                        session: LeaveSessionSelector::Any,
                        attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                        origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
                    })
                    .mailbox_timeout(Duration::from_secs(30))
                    .reply_timeout(Duration::from_secs(30))
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = std::time::Instant::now();
        let result = ask_leave_bounded(
            &room_actor,
            LeaveByRealJid {
                sender_jid: occupants[65].clone(),
                cause: OccupancyLeaveCause::Disconnect,
                session: LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert!(matches!(result, Err(LeaveAskFailure::Timeout)));
        assert!(
            elapsed < Duration::from_secs(6),
            "the combined ask must time out once, not after stacked mailbox+reply waits: {elapsed:?}"
        );

        room_actor.kill();
        room_actor.wait_for_shutdown().await;
        wedging_leave.abort();
        for handle in mailbox_fillers {
            handle.abort();
        }
    }

    #[tokio::test]
    async fn ask_leave_bounded_maps_handler_errors() {
        let store = CleanupProjectionStore::new();
        let state = clustered_state_with_store(store.clone()).await;
        let room_jid = room_jid("ask-leave-bounded-room-sealed");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        let alice = full_jid("alice@example.com/web");
        join_member(&room_actor, &alice, "alice").await;
        store.set_leave_mode(LeaveProjectionMode::NotOwner);

        let result = ask_leave_bounded(
            &room_actor,
            LeaveByRealJid {
                sender_jid: alice,
                cause: OccupancyLeaveCause::Disconnect,
                session: LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            },
        )
        .await;

        assert!(matches!(
            result,
            Err(LeaveAskFailure::Handler(
                waddle_xmpp::muc::room_actor::RoomActorError::RoomSealed
            ))
        ));
    }

    #[tokio::test]
    async fn ask_leave_bounded_maps_stopped_actor_to_transport() {
        let state = create_test_websocket_state().await;
        let room_jid = room_jid("ask-leave-bounded-transport");
        let room_actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid,
                waddle_id: "w".to_string(),
                channel_id: "c".to_string(),
                config: RoomConfig::default(),
            })
            .await
            .expect("create room");
        room_actor.kill();
        room_actor.wait_for_shutdown().await;

        let result = ask_leave_bounded(
            &room_actor,
            LeaveByRealJid {
                sender_jid: full_jid("alice@example.com/web"),
                cause: OccupancyLeaveCause::Disconnect,
                session: LeaveSessionSelector::Any,
                attempt: waddle_xmpp::muc::room_actor::LeaveAttemptId::generate(),
                origin: waddle_xmpp::muc::room_actor::LeaveOrigin::Fresh,
            },
        )
        .await;

        assert!(matches!(result, Err(LeaveAskFailure::Transport)));
    }
}

async fn retire_ingress_stream(
    state: &WebSocketState,
    stream_id: &waddle_xmpp::pending_delivery::SmSessionId,
) {
    if let Err(error) = Box::pin(state.deps.protocol.ingress.forget_stream(stream_id)).await {
        warn!(%stream_id, %error, "failed to retire ingress stream");
    }
}

#[cfg(all(test, feature = "clustering"))]
mod remote_muc_retry_tests {
    use super::super::tests::create_test_websocket_state;
    use super::*;

    #[test]
    fn cancelled_remote_cleanup_restores_only_unfinished_current_snapshots() {
        let inventory = super::super::state::RemoteMucMemberships::default();
        let jid: FullJid = "departed@example.com/web".parse().unwrap();
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let rooms: Vec<BareJid> = ["done", "replaced", "left", "pending"]
            .into_iter()
            .map(|room| format!("{room}@muc.example.com").parse().unwrap())
            .collect();
        for room in &rooms {
            inventory.record_join(&jid, room, "departed", generation);
        }
        let mut guards: Vec<_> = inventory
            .take_for_occupant(&jid)
            .into_iter()
            .map(|snapshot| RemoteMucCleanupGuard {
                memberships: &inventory,
                snapshot,
                armed: true,
            })
            .collect();
        guards
            .iter_mut()
            .find(|guard| guard.snapshot.room() == &rooms[0])
            .unwrap()
            .forget();
        inventory.record_join(
            &jid,
            &rooms[1],
            "successor",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        inventory.record_leave(&jid, &rooms[2]);
        let pending = guards
            .iter_mut()
            .find(|guard| guard.snapshot.room() == &rooms[3])
            .unwrap();
        pending.snapshot.retry.failed(std::time::Instant::now());
        let expected_retry = pending.snapshot.retry.clone();
        drop(guards);

        assert!(!inventory.contains(&jid, &rooms[0]));
        assert_eq!(
            inventory.nick_for(&jid, &rooms[1]).as_deref(),
            Some("successor")
        );
        assert!(!inventory.contains(&jid, &rooms[2]));
        let restored = inventory.take_for_occupant(&jid);
        assert_eq!(
            restored
                .iter()
                .find(|snapshot| snapshot.room() == &rooms[3])
                .unwrap()
                .retry,
            expected_retry
        );
    }

    #[tokio::test]
    async fn restored_remote_cleanup_cannot_reclaim_a_later_retry_tombstone() {
        let state = create_test_websocket_state().await;
        let inventory = &state.deps.protocol.remote_muc_memberships;
        let jid: FullJid = "departed@example.com/web".parse().unwrap();
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        inventory.record_join(
            &jid,
            &room,
            "departed",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        let snapshot = inventory.take_for_occupant(&jid).pop().unwrap();
        let mut original = RemoteMucCleanupGuard {
            memberships: inventory,
            snapshot,
            armed: true,
        };
        original.retain_failed(&state);
        let retry_snapshot = inventory.take_for_occupant(&jid).pop().unwrap();
        assert!(!retry_snapshot.retry.ready(std::time::Instant::now()));
        drop(original);
        assert!(
            inventory.snapshot_is_current_tombstone(&retry_snapshot),
            "the new attempt owns this tombstone"
        );
        inventory.restore_snapshot_if_current(&retry_snapshot);
        assert_eq!(
            inventory.take_for_occupant(&jid).pop().unwrap().retry,
            retry_snapshot.retry
        );
    }

    #[tokio::test]
    async fn timed_out_bind_restores_all_remote_memberships_before_retrying() {
        use super::super::registration::{
            register_bound_connection_after_frame, RegistrationAfterFrame,
        };
        use super::super::tests::create_test_websocket_state_with_clustering;
        use crate::clustering::route_bridge::{wire_for_test, OrderedRelayDeliveryBridge};
        use waddle_xmpp::ownership::{InProcessClaimStore, NodeIdentity, SharedNodeIdentity};

        let claims = Arc::new(InProcessClaimStore::new());
        let identity = SharedNodeIdentity::new(NodeIdentity::new("local", "bind-cancel"));
        let bridge = OrderedRelayDeliveryBridge::new(
            tokio_util::sync::CancellationToken::new(),
            &crate::config::ClusteringMessagingConfig::default(),
        );
        let state = create_test_websocket_state_with_clustering(
            crate::clustering::ClusteringHandles {
                claim_store: Some(claims.clone()),
                node_identity: Some(identity.clone()),
                ordered_relay_delivery_bridge: Some(bridge.clone()),
                ..Default::default()
            },
            Arc::new(waddle_xmpp::stream_management::InMemorySmSessionRegistry::new()),
        )
        .await;
        wire_for_test(&bridge, &state, claims, identity).await;
        let jid: FullJid = "departed@example.com/cancel-bind".parse().unwrap();
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        crate::occupancy_authority::publish(
            state.deps.app_state.db_pool.global(),
            &jid,
            generation,
        )
        .await
        .unwrap();
        let rooms: Vec<BareJid> = ["first@muc.example.com", "second@muc.example.com"]
            .into_iter()
            .map(|room| room.parse().unwrap())
            .collect();
        for room in &rooms {
            state
                .deps
                .protocol
                .remote_muc_memberships
                .record_join(&jid, room, "departed", generation);
        }

        // The real bind's ten-second outer timeout cancels cleanup after it
        // tombstones the whole batch. A second attempt must still encounter
        // that cleanup obligation, rather than publishing an empty-inventory bind.
        for _ in 0..2 {
            let reached = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let bind = tokio::spawn({
                let state = state.clone();
                let jid = jid.clone();
                let reached = reached.clone();
                async move {
                    REMOTE_MUC_CLEANUP_TAKEN_GATE
                        .scope((reached, release), async move {
                            let mut conn = WsConnState::new();
                            conn.phase = ConnectionPhase::ready(jid, false);
                            let (tx, _rx) = mpsc::channel(4);
                            let mut pending = Some(tx);
                            let outcome = register_bound_connection_after_frame(
                                &state,
                                "example.com",
                                &mut conn,
                                &mut pending,
                            )
                            .await;
                            (outcome, conn.registry_owner.is_none(), pending.is_some())
                        })
                        .await
                }
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
                .await
                .expect("every bind must reach retained remote cleanup");
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_secs(11)).await;
            let (outcome, unpublished, sender_retained) = bind.await.unwrap();
            tokio::time::resume();
            assert!(matches!(
                outcome,
                RegistrationAfterFrame::SessionInitializationFailed
            ));
            assert!(unpublished && sender_retained);
            assert!(!state.deps.protocol.connection_registry.is_connected(&jid));
            for room in &rooms {
                assert!(state
                    .deps
                    .protocol
                    .remote_muc_memberships
                    .contains(&jid, room));
            }
        }
    }

    #[tokio::test]
    async fn bind_retirement_retries_backed_off_exact_generation_without_admitting_failure() {
        let state = create_test_websocket_state().await;
        let occupant: FullJid = "departed@example.com/web".parse().unwrap();
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let memberships = &state.deps.protocol.remote_muc_memberships;
        memberships.record_join(&occupant, &room, "departed", generation);
        assert!(!retire_occupancy_before_bind(&state, &occupant, generation).await);
        let first = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert!(!first.retry.ready(std::time::Instant::now()));
        memberships.restore_snapshot_if_current(&first);

        assert!(
            !cleanup_muc_presence(
                &state,
                &occupant,
                LeaveSessionSelector::Generation(generation),
                MucRemovalCause::Voluntary,
            )
            .await
        );
        let ordinary = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert_eq!(
            ordinary.retry, first.retry,
            "ordinary cleanup respects backoff"
        );
        memberships.restore_snapshot_if_current(&ordinary);

        assert!(
            !retire_occupancy_before_bind(&state, &occupant, generation).await,
            "a retried cleanup failure must still refuse bind admission"
        );
        let retried = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert_ne!(
            retried.retry, first.retry,
            "bind must actually retry during backoff"
        );
        memberships.restore_snapshot_if_current(&retried);

        let replacement = waddle_xmpp_core::OccupancySessionGeneration::mint();
        memberships.record_join(&occupant, &room, "replacement", replacement);
        assert!(retire_occupancy_before_bind(&state, &occupant, generation).await);
        let retained = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert_eq!(retained.occupant_session(), replacement);
        assert_eq!(retained.nick(), "replacement");
    }

    #[tokio::test]
    async fn bind_retirement_converges_backed_off_membership_after_bridge_recovers() {
        use super::super::tests::create_test_websocket_state_with_clustering;
        use crate::clustering::route_bridge::{wire_for_test, OrderedRelayDeliveryBridge};
        use waddle_xmpp::ownership::{InProcessClaimStore, NodeIdentity, SharedNodeIdentity};

        let claims = Arc::new(InProcessClaimStore::new());
        let identity = SharedNodeIdentity::new(NodeIdentity::new("local", "recovered"));
        let bridge = OrderedRelayDeliveryBridge::new(
            tokio_util::sync::CancellationToken::new(),
            &crate::config::ClusteringMessagingConfig::default(),
        );
        let state = create_test_websocket_state_with_clustering(
            crate::clustering::ClusteringHandles {
                claim_store: Some(claims.clone()),
                node_identity: Some(identity.clone()),
                ordered_relay_delivery_bridge: Some(bridge.clone()),
                ..Default::default()
            },
            Arc::new(waddle_xmpp::stream_management::InMemorySmSessionRegistry::new()),
        )
        .await;
        wire_for_test(&bridge, &state, claims, identity).await;
        let jid: FullJid = "departed@example.com/web".parse().unwrap();
        let room: BareJid = "gone@muc.example.com".parse().unwrap();
        let generation = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let memberships = &state.deps.protocol.remote_muc_memberships;
        memberships.record_join(&jid, &room, "departed", generation);
        let mut backed_off = memberships.take_for_occupant(&jid).pop().unwrap();
        backed_off.retry.failed(std::time::Instant::now());
        memberships.restore_snapshot_if_current(&backed_off);

        assert!(retire_occupancy_before_bind(&state, &jid, generation).await);
        assert!(memberships.take_for_occupant(&jid).is_empty());
    }

    #[tokio::test]
    async fn failed_remote_cleanup_backs_off_without_losing_membership_or_resetting_on_poll() {
        let state = create_test_websocket_state().await;
        let occupant: FullJid = "departed@example.com/web".parse().unwrap();
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        let memberships = &state.deps.protocol.remote_muc_memberships;
        memberships.record_join(
            &occupant,
            &room,
            "departed",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        assert!(
            !cleanup_remote_muc_presence(
                &state,
                &occupant,
                None,
                u64::MAX,
                MembershipGenerationFilter::Any,
                RemoteCleanupRetryPolicy::RespectBackoff,
            )
            .await
        );
        let first = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert!(
            !first.retry.ready(std::time::Instant::now()),
            "a failed relay must back off"
        );
        memberships.restore_snapshot_if_current(&first);
        assert!(
            !cleanup_remote_muc_presence(
                &state,
                &occupant,
                None,
                u64::MAX,
                MembershipGenerationFilter::Any,
                RemoteCleanupRetryPolicy::RespectBackoff,
            )
            .await
        );
        let polled = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert_eq!(
            first.retry, polled.retry,
            "polling during backoff must not consume attempts or slide the deadline"
        );
        memberships.restore_snapshot_if_current(&polled);
        memberships.record_join(
            &occupant,
            &room,
            "replacement",
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        );
        memberships.restore_snapshot_if_current(&first);
        let replacement = memberships.take_for_occupant(&occupant).pop().unwrap();
        assert!(replacement.retry.ready(std::time::Instant::now()));
        assert_eq!(replacement.nick(), "replacement");
    }
    #[tokio::test]
    async fn remote_cleanup_rechecks_foreign_claim_release_before_acquiring() {
        use waddle_xmpp::ownership::{
            ClaimStore, Entity, EntityType, InProcessClaimStore, NodeIdentity, SharedNodeIdentity,
        };
        let store = Arc::new(InProcessClaimStore::new());
        let local = NodeIdentity::new("local", "incarnation");
        let foreign = NodeIdentity::new("foreign", "incarnation");
        let entity = Entity::new(EntityType::UserActor, "departed@example.com");
        let claims = crate::clustering::ClusteringHandles {
            claim_store: Some(store.clone()),
            node_identity: Some(SharedNodeIdentity::new(local.clone())),
            ..Default::default()
        };
        assert!(remote_muc_cleanup_claim_available(&claims, &entity)
            .await
            .unwrap());
        let epoch = store.acquire(&entity, &foreign).await.unwrap();
        assert!(!remote_muc_cleanup_claim_available(&claims, &entity)
            .await
            .unwrap());
        assert_eq!(
            store.current_claim(&entity).await.unwrap().unwrap().owner,
            foreign
        );
        store.release_exact(&entity, &foreign, epoch).await.unwrap();
        assert!(remote_muc_cleanup_claim_available(&claims, &entity)
            .await
            .unwrap());
        store.acquire(&entity, &local).await.unwrap();
        assert!(remote_muc_cleanup_claim_available(&claims, &entity)
            .await
            .unwrap());
    }
}

#[cfg(all(test, feature = "clustering"))]
#[path = "cleanup/remote_muc_observation_tests.rs"]
mod remote_muc_observation_tests;
