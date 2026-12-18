//! Side-effect glue from MUC presence-unavailable / disconnect cleanup
//! into the LiveKit SFU registry.
//!
//! Without this, a session's SFU participant outlives its XMPP
//! presence: if a user closes the tab or their stream-management
//! session expires, the room actor processes a `LeaveByRealJid` but
//! the SFU never hears about it until LiveKit's own (long) timeout.
//! Meanwhile the channel UI keeps showing the user as "in call" and
//! the previously-issued JWT remains replayable.
//!
//! The XEP-0045 leave path is the authoritative XMPP signal that a
//! user is no longer in the room; mirroring it onto
//! [`waddle_sfu::SfuService::unregister_call_participant`] keeps the
//! SFU's view of the world in lock-step with XMPP. The SFU call
//! registry is keyed by the room JID (the call-id) and the user's
//! full JID (the identity), and `unregister_call_participant` is
//! idempotent — calling it for rooms the user never had a media
//! session in is a benign no-op.

use jid::{BareJid, FullJid};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use waddle_sfu::{
    CallId, Identity, MediaCapabilities, ObservedCallSids, ParticipantRemovalCause,
    SessionScopedTeardown, SidObservationDisposition, TeardownDisposition, TeardownReceipt,
    TeardownResolution,
};
use waddle_xmpp_core::types::{Moderation, Voice};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::state::WebSocketState;
use crate::call_binding_runtime::{CallBindingManager, CallBindingManagerError};
use crate::call_teardown_outbox::{
    AuthorizationRecheckCause, CallTeardownIntent, CallTeardownOutboxError, TeardownTarget,
};

pub(crate) fn derive_room_voice_from_snapshot(
    room: &waddle_xmpp::muc::MucRoom,
    config: &waddle_xmpp::muc::RoomConfig,
) -> Vec<(FullJid, Voice)> {
    let moderation = Moderation::from_moderated_flag(config.moderated);
    let mut voices: Vec<(FullJid, Voice)> = room
        .occupants
        .values()
        .flat_map(|occupant| {
            let voice = occupant.role.voice(moderation);
            room.occupant_sessions(&occupant.nick)
                .into_iter()
                .map(move |session| (session, voice))
        })
        .collect();
    voices.sort_by_key(|voice| voice.0.to_string());
    voices
}

/// Resolve the owning tenant's durable incumbent before any existing-action
/// provider work. No binding means there is nothing to tear down or moderate.
pub(crate) async fn resolve_sfu_for_room(
    manager: Option<&std::sync::Arc<crate::call_binding_runtime::CallBindingManager>>,
    legacy: Option<&std::sync::Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
) -> Result<
    Option<std::sync::Arc<dyn waddle_sfu::SfuService>>,
    crate::call_binding_runtime::CallBindingManagerError,
> {
    let Some(manager) = manager else {
        return Ok(legacy.cloned());
    };
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return Ok(None);
    };
    let binding = match manager.resolve_existing(&call_id).await {
        Ok(Some(binding)) => binding,
        Ok(None) | Err(crate::call_binding_runtime::CallBindingManagerError::UnknownOwner) => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    manager
        .router()
        .bound_sfu(&call_id, binding.id)
        .map(|sfu| sfu.service.clone())
        .map(Some)
        .ok_or(crate::call_binding_runtime::CallBindingManagerError::ProviderUnavailable)
}

/// Tear down `jid`'s SFU participant in `room_jid`, if a SFU is
/// configured for this deployment.
///
/// No-op when:
/// - the server registered no call service (then
///   `state.deps.protocol.sfu` is `None` and there is no SFU to update),
/// - the room JID cannot be converted into a valid call-id (the
///   call-id grammar is stricter than the JID grammar, so this can
///   theoretically reject some MUC bare JIDs — those are rooms with
///   no calling capability and there is nothing on the SFU to undo
///   for them anyway).
pub(crate) async fn unregister_participant_from_room_if_occupant_matches(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    occupant: OccupancySessionGeneration,
    unbound: waddle_sfu::UnboundOccupantPolicy,
    observed_sids: Option<&ObservedCallSids>,
) -> Option<SessionScopedTeardown> {
    unregister_occupant(
        state,
        room_jid,
        jid,
        occupant,
        unbound,
        observed_sids,
        false,
    )
    .await
}

/// A media-only Muji clear leaves the MUC seat in place. The occupancy
/// generation can still be used by a subsequent fresh advertisement; do not
/// replay a delayed removal against it without re-checking that advertisement.
pub(crate) async fn unregister_after_muji_clear(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    occupant: OccupancySessionGeneration,
) {
    let _ = unregister_occupant(
        state,
        room_jid,
        jid,
        occupant,
        waddle_sfu::UnboundOccupantPolicy::TearDown,
        None,
        true,
    )
    .await;
}

async fn unregister_occupant(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    occupant: OccupancySessionGeneration,
    unbound: waddle_sfu::UnboundOccupantPolicy,
    observed_sids: Option<&ObservedCallSids>,
    media_only: bool,
) -> Option<SessionScopedTeardown> {
    let manager = state.deps.app_state.call_binding_manager();
    match resolve_sfu_for_room(manager, state.deps.protocol.sfu.as_ref(), room_jid).await {
        Ok(Some(sfu)) => {
            let result = unregister_participant_via_sfu_if_occupant_matches(
                &sfu,
                room_jid,
                jid,
                occupant,
                unbound,
                observed_sids,
            )?;
            match result {
                SessionScopedTeardown::Applied(TeardownDisposition::Pending(receipt)) => {
                    match committed_departure(receipt).await {
                        Ok(TeardownResolution::Applied(state)) => Some(
                            SessionScopedTeardown::Applied(TeardownDisposition::Applied(state)),
                        ),
                        Ok(_) => Some(SessionScopedTeardown::SessionMismatch),
                        Err(error) => {
                            tracing::warn!(%error, "SFU departure did not confirm persistence");
                            None
                        }
                    }
                }
                immediate => Some(immediate),
            }
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(room = %room_jid, %error, "retaining unavailable SFU departure");
            if let Some(manager) = manager {
                let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
                    return None;
                };
                let mut binding_id = read_deferred_binding(manager, &call_id).await?;
                // An observed binding from a late webhook cannot be
                // redirected into the current call's provider.
                if let Some(observed) = observed_sids.and_then(|sids| sids.binding_id) {
                    if binding_id.is_some_and(|current| current != observed) {
                        return None;
                    }
                    binding_id = Some(observed);
                }
                let intent = deferred_occupant_departure(
                    call_id,
                    binding_id,
                    room_jid,
                    jid,
                    occupant,
                    observed_sids,
                    media_only,
                );
                let _ = persist_deferred(manager, vec![intent], true).await;
            }
            None
        }
    }
}

fn deferred_occupant_departure(
    call_id: CallId,
    binding_id: Option<waddle_sfu::CallBindingId>,
    room_jid: &BareJid,
    jid: &FullJid,
    occupant: OccupancySessionGeneration,
    observed_sids: Option<&ObservedCallSids>,
    media_only: bool,
) -> CallTeardownIntent {
    let target = if binding_id.is_some() && !media_only {
        TeardownTarget::DisplacedParticipant {
            identity: jid.clone(),
            participant_sid: observed_sids.and_then(|sids| sids.participant_sid.clone()),
            cause: crate::call_teardown_outbox::RetirementCause::Departed,
        }
    } else {
        TeardownTarget::MucAuthorizationRecheck {
            room_jid: room_jid.clone(),
            identity: jid.clone(),
            cause: AuthorizationRecheckCause::VoluntaryDeparture,
        }
    };
    CallTeardownIntent {
        call_id,
        binding_id,
        target,
        // Every departure carries its original occupancy generation,
        // including an unpinned retry. Missing binding storage is not evidence of moderation.
        occupant: Some(occupant),
        generation: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: observed_sids.and_then(|sids| sids.room_sid.clone()),
        session: None,
    }
}

/// SFU-handle variant of [`unregister_participant_from_room_if_occupant_matches`] for
/// callers that do not hold a `WebSocketState`.
pub(crate) fn unregister_participant_via_sfu_if_occupant_matches(
    sfu: &std::sync::Arc<dyn waddle_sfu::SfuService>,
    room_jid: &BareJid,
    jid: &FullJid,
    occupant: OccupancySessionGeneration,
    unbound: waddle_sfu::UnboundOccupantPolicy,
    observed_sids: Option<&ObservedCallSids>,
) -> Option<SessionScopedTeardown> {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return None;
    };
    let identity = Identity::from_jid(jid.clone());
    Some(sfu.unregister_call_participant_if_occupant_matches(
        &call_id,
        &identity,
        occupant,
        unbound,
        waddle_sfu::SidEvidence::NotSignaling,
        observed_sids,
    ))
}

/// SFU-handle variant of [`unregister_participant_from_room_ungated`] for
/// callers that don't hold a `WebSocketState` (the admin V2 command
/// handlers receive the SFU as an explicit dependency).
pub(crate) fn unregister_participant_via_sfu_ungated(
    sfu: &std::sync::Arc<dyn waddle_sfu::SfuService>,
    room_jid: &BareJid,
    jid: &FullJid,
) {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        // Room JID couldn't round-trip into a CallId, which means it
        // could never have been used to mint a join token either —
        // there's nothing to undo.
        return;
    };
    let identity = Identity::from_jid(jid.clone());
    let _ = sfu.unregister_call_participant(&call_id, &identity, None);
}

pub(crate) async fn unregister_participant_from_room_ungated(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
) {
    let _ = converge_moderation_deltas_inner(
        state.deps.app_state.call_binding_manager(),
        state.deps.protocol.sfu.as_ref(),
        room_jid,
        std::slice::from_ref(jid),
        &[],
        true,
        RemovalConvergence::Immediate,
    )
    .await;
}

/// Push a session's XEP-0045 voice grant through an explicit SFU handle.
pub(crate) fn apply_voice_grants_via_sfu(
    sfu: &std::sync::Arc<dyn waddle_sfu::SfuService>,
    room_jid: &BareJid,
    jid: &FullJid,
    voice: Voice,
) {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return;
    };
    let identity = Identity::from_jid(jid.clone());
    sfu.update_participant_capabilities(
        &call_id,
        &identity,
        MediaCapabilities::from_muc_voice(voice),
    );
}

fn effective_voice_changes<'a>(
    removed_sessions: &[FullJid],
    voice_changes: &'a [(FullJid, Voice)],
) -> Vec<(&'a FullJid, Voice)> {
    let removed: HashSet<&FullJid> = removed_sessions.iter().collect();
    let mut fused = BTreeMap::new();
    for (session, voice) in voice_changes {
        if removed.contains(session) {
            continue;
        }
        fused.insert(session, *voice);
    }
    fused.into_iter().collect()
}

pub(crate) fn converge_moderation_deltas_via_sfu(
    sfu: Option<&std::sync::Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
    removed_sessions: &[FullJid],
    voice_changes: &[(FullJid, Voice)],
) {
    let Some(sfu) = sfu else {
        return;
    };
    for removed in removed_sessions {
        unregister_participant_via_sfu_ungated(sfu, room_jid, removed);
    }
    for (session, voice) in effective_voice_changes(removed_sessions, voice_changes) {
        apply_voice_grants_via_sfu(sfu, room_jid, session, voice);
    }
}

/// A failed handle lookup can still leave a durable incumbent. Capture that
/// identity without touching the provider. If even storage could not be
/// read, retain an unpinned authorization recheck rather than guessing.
async fn read_deferred_binding(
    manager: &CallBindingManager,
    call_id: &CallId,
) -> Option<Option<waddle_sfu::CallBindingId>> {
    match manager.read_active_binding(call_id).await {
        Ok(Some(binding)) => Some(Some(binding.id)),
        Ok(None) | Err(CallBindingManagerError::UnknownOwner) => None,
        Err(error) => {
            tracing::warn!(%call_id, %error, "durable binding unavailable; retaining current authorization recheck");
            Some(None)
        }
    }
}

/// Persist before returning whenever the tenant database is healthy. A
/// durable room-effect producer can retain its own source row on error; an
/// inline producer has already applied membership and hands the same exact
/// obligation to the tenant's cancellable persistence supervisor.
async fn persist_deferred(
    manager: &Arc<CallBindingManager>,
    intents: Vec<CallTeardownIntent>,
    retain_inline: bool,
) -> Result<(), CallTeardownOutboxError> {
    let Some(first) = intents.first() else {
        return Ok(());
    };
    let call_id = first.call_id.clone();
    let result = match manager.binding_outbox(&call_id) {
        Some(store) => store.enqueue_batch(&intents).await.map(|_| ()),
        None => Err(CallTeardownOutboxError::OwningTenantUnavailable),
    };
    if let Err(error) = &result {
        tracing::warn!(%call_id, %error, "deferred MUC media work could not commit; retaining retry");
        if retain_inline {
            // Retain the obligation until actual SQL commit. A supervisor
            // can be cancelled by a runtime rebuild before its batch lands.
            // Resolve the replacement tenant again in that case.
            let manager = Arc::clone(manager);
            tokio::spawn(async move {
                let mut delay = Duration::from_secs(1);
                loop {
                    match manager.binding_persistence(&call_id) {
                        Ok(supervisor) => {
                            if supervisor.persist_batch(intents.clone()).await {
                                break;
                            }
                        }
                        Err(
                            CallBindingManagerError::UnknownOwner
                            | CallBindingManagerError::Stopped,
                        ) => break,
                        Err(_) => {}
                    }
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2).min(Duration::from_secs(60));
                }
            });
        }
    }
    result
}

fn authorization_recheck_intent(
    call_id: &CallId,
    binding_id: Option<waddle_sfu::CallBindingId>,
    room_jid: &BareJid,
    identity: &FullJid,
    cause: AuthorizationRecheckCause,
) -> CallTeardownIntent {
    CallTeardownIntent {
        binding_id,
        call_id: call_id.clone(),
        target: TeardownTarget::MucAuthorizationRecheck {
            room_jid: room_jid.clone(),
            identity: identity.clone(),
            cause,
        },
        generation: None,
        occupant: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: None,
        session: None,
    }
}

// The reporter keeps custody on timeout. A durable caller must retain its
// own source row until the commit is confirmed or supersession is proven.
async fn committed_departure(
    receipt: TeardownReceipt,
) -> Result<TeardownResolution, CallTeardownOutboxError> {
    match tokio::time::timeout(Duration::from_secs(5), receipt.wait()).await {
        Err(_) | Ok(TeardownResolution::Abandoned) => {
            Err(CallTeardownOutboxError::OwningTenantUnavailable)
        }
        Ok(result) => Ok(result),
    }
}

/// The webhook and periodic paths already hold an exact binding from
/// their observation. Keep immediate local unregister and its typed bound
/// provider teardown for tracked participants. Otherwise persist the
/// authorization recheck against the observed binding.
pub(crate) async fn evict_bound_unauthorized_participant(
    manager: &CallBindingManager,
    call_id: &CallId,
    binding_id: waddle_sfu::CallBindingId,
    room_jid: &BareJid,
    identity: &FullJid,
) -> Result<(), CallTeardownOutboxError> {
    let cause = ParticipantRemovalCause::AuthorizationRevoked;
    match manager
        .router()
        .with_binding_service(call_id, binding_id, |sfu| {
            sfu.unregister_call_participant_for_removal(
                call_id,
                &Identity::from_jid(identity.clone()),
                None,
                cause,
            )
        }) {
        Some(TeardownDisposition::Pending(receipt)) => {
            committed_departure(receipt).await?;
            return Ok(());
        }
        Some(TeardownDisposition::Applied(_) | TeardownDisposition::StaleSid) => return Ok(()),
        Some(TeardownDisposition::UntrackedParticipant) | None => {}
    }
    let store = manager
        .binding_outbox(call_id)
        .ok_or(CallTeardownOutboxError::OwningTenantUnavailable)?;
    store
        .enqueue(authorization_recheck_intent(
            call_id,
            Some(binding_id),
            room_jid,
            identity,
            AuthorizationRecheckCause::Removal(cause),
        ))
        .await
        .map(|_| ())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemovalConvergence {
    /// Unscoped cleanup (including destroy) must be able to clear media
    /// without a remaining room actor.
    Immediate,
    /// A live room's explicit moderation decision must preserve its
    /// removal cause across the existing guarded provider work.
    Moderation,
}

/// Mirror moderation removals and voice updates immediately to the
/// incumbent; retain typed authorization rechecks for untracked participants
/// or an unavailable provider.
/// Never replay an old FullJID-only delta against a successor admission.
pub(crate) async fn converge_moderation_deltas(
    manager: Option<&Arc<CallBindingManager>>,
    legacy: Option<&Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
    removed_sessions: &[FullJid],
    voice_changes: &[(FullJid, Voice)],
) -> Result<(), CallTeardownOutboxError> {
    converge_moderation_deltas_inner(
        manager,
        legacy,
        room_jid,
        removed_sessions,
        voice_changes,
        true,
        RemovalConvergence::Moderation,
    )
    .await
}

/// The durable room-effect row already owns the eviction. If the call queue
/// insert fails it retains that row for retry rather than spawning a second
/// in-memory obligation.
pub(crate) async fn converge_moderation_deltas_from_room_effect(
    manager: Option<&Arc<CallBindingManager>>,
    legacy: Option<&Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
    removed_sessions: &[FullJid],
    voice_changes: &[(FullJid, Voice)],
) -> Result<(), CallTeardownOutboxError> {
    converge_moderation_deltas_inner(
        manager,
        legacy,
        room_jid,
        removed_sessions,
        voice_changes,
        false,
        RemovalConvergence::Moderation,
    )
    .await
}

async fn converge_moderation_deltas_inner(
    manager: Option<&Arc<CallBindingManager>>,
    legacy: Option<&Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
    removed_sessions: &[FullJid],
    voice_changes: &[(FullJid, Voice)],
    retain_inline: bool,
    removals: RemovalConvergence,
) -> Result<(), CallTeardownOutboxError> {
    if removed_sessions.is_empty() && voice_changes.is_empty() {
        return Ok(());
    }
    let Some(manager) = manager else {
        converge_moderation_deltas_via_sfu(legacy, room_jid, removed_sessions, voice_changes);
        return Ok(());
    };
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return Ok(());
    };
    // Capture the durable incarnation before touching media. If provider
    // recovery or a new admission races this path, do not retarget an old
    // FullJID-only delta to a successor.
    let Some(binding_id) = read_deferred_binding(manager, &call_id).await else {
        return Ok(());
    };
    let voice_changes = effective_voice_changes(removed_sessions, voice_changes);
    let mut affected: BTreeMap<_, _> = voice_changes
        .iter()
        .map(|&(identity, _)| (identity, AuthorizationRecheckCause::VoiceConvergence))
        .collect();
    let removal_cause = match removals {
        RemovalConvergence::Immediate => AuthorizationRecheckCause::Legacy,
        RemovalConvergence::Moderation => {
            AuthorizationRecheckCause::Removal(ParticipantRemovalCause::Moderation)
        }
    };
    let mut routed = false;
    let mut pending_removals = Vec::new();
    let mut commits = Vec::new();
    if let Some(id) = binding_id {
        match manager.resolve_existing(&call_id).await {
            Ok(Some(binding)) if binding.id == id => {
                routed = manager
                    .router()
                    .with_binding_service(&call_id, id, |sfu| {
                        for removed in removed_sessions {
                            match removals {
                                RemovalConvergence::Immediate => {
                                    unregister_participant_via_sfu_ungated(&sfu, room_jid, removed);
                                }
                                RemovalConvergence::Moderation => {
                                    let identity = Identity::from_jid(removed.clone());
                                    let result = sfu.unregister_call_participant_for_removal(
                                        &call_id,
                                        &identity,
                                        None,
                                        ParticipantRemovalCause::Moderation,
                                    );
                                    if let TeardownDisposition::Pending(receipt) = result {
                                        commits.push(receipt);
                                        continue;
                                    }
                                    if matches!(result, TeardownDisposition::UntrackedParticipant) {
                                        // The recheck uses current room authority and the
                                        // durable binding, even before registry recovery.
                                        affected.insert(removed, removal_cause);
                                    }
                                    if !retain_inline {
                                        pending_removals.extend(
                                            sfu.pending_participant_removals(&call_id, &identity)
                                                .into_iter()
                                                .map(|receipt| (Arc::clone(&sfu), receipt)),
                                        );
                                    }
                                }
                            }
                        }
                        // Preserve immediate voice convergence. A loaded handle
                        // is not proof its update succeeded, so retain durable
                        // confirmation for these identities as well.
                        for &(session, voice) in &voice_changes {
                            apply_voice_grants_via_sfu(&sfu, room_jid, session, voice);
                        }
                    })
                    .is_some();
            }
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::warn!(room = %room_jid, %error, "bound SFU unavailable; retaining moderation authorization recheck");
            }
        }
    }
    // All removal writers have already started. Wait concurrently so a
    // room-wide moderation action gets one five-second budget.
    // A tracked removal whose commit fails must not drop the rechecks owed
    // to the other sessions of the same action (an untracked resource, a
    // voice change): persist those below, then report the failure.
    let committed = async {
        futures::future::try_join_all(commits.into_iter().map(committed_departure)).await?;
        // Room-effect rows own durable removal until the exact staged report
        // has committed. The asynchronous reporter may already have persisted
        // and acknowledged it; queued-dedupe makes overlapping persistence safe.
        if !pending_removals.is_empty() {
            let outbox = manager
                .binding_outbox(&call_id)
                .ok_or(CallTeardownOutboxError::OwningTenantUnavailable)?;
            for (sfu, receipt) in pending_removals {
                outbox.enqueue(receipt.intent.clone().into()).await?;
                sfu.acknowledge_media_retirement(&receipt);
            }
        }
        Ok(())
    }
    .await;
    if !routed {
        for identity in removed_sessions {
            affected.insert(identity, removal_cause);
        }
    }
    let intents = affected
        .into_iter()
        .map(|(identity, cause)| {
            authorization_recheck_intent(&call_id, binding_id, room_jid, identity, cause)
        })
        .collect();
    let persisted = persist_deferred(manager, intents, retain_inline).await;
    committed.and(persisted)
}

/// What [`enforce_current_voice_grants`] established about one live
/// SFU participant's authorization, from THIS process's room map.
///
/// The distinction between [`Self::NoLocalRoomActor`] and every other
/// variant is load-bearing for clustering (#1594): only a LOCAL room
/// actor's answer is authoritative. An absent actor means "the room
/// may be claimed by another replica", never "not an occupant" —
/// treating absence as authorization evidence would evict legitimate
/// occupants from roughly every join that lands on a non-owning node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantEnforcement {
    /// The occupant's current voice was pushed to the SFU.
    Applied,
    /// A local (authoritative) actor answered "not an occupant"; the
    /// participant's eviction was applied (legacy) or durably queued.
    EvictedNonOccupant,
    /// No room actor in this process — the claim may live on another
    /// replica. No side effect was performed.
    NoLocalRoomActor,
    /// The registry or actor lookup failed transiently. No side effect
    /// was performed; retrying may succeed.
    LookupFailed,
    /// This deployment has no SFU configured; there is nothing to
    /// enforce against.
    SfuNotConfigured,
}

/// The side-effect-free half of [`enforce_current_voice_grants`]:
/// THIS process's room actor's authoritative answer about one live
/// SFU participant, with no SFU effect performed. Split out so the
/// #1594 relayed path can re-validate its room claim BETWEEN deriving
/// the answer and acting on it — binding the (possibly slow) actor
/// answer to the claim it was derived under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VoiceDerivation {
    /// A local actor answered with the occupant's current voice.
    Occupant(Voice),
    /// A local (authoritative) actor answered "not an occupant", or the
    /// canonical grants of a managed room do not admit the account.
    NotOccupant,
    /// No room actor in this process — cannot determine anything.
    NoLocalRoomActor,
    /// The registry or actor lookup failed transiently.
    LookupFailed,
}

/// Resolve `full_jid`'s current XEP-0045 voice from THIS process's
/// room actor.
///
/// Performs no SFU side effects — the state-changing half lives in
/// [`apply_derived_enforcement`], so the #1594 relayed path can
/// re-validate its room claim between the two. The failure branches
/// DO emit their diagnostic WARN here, deliberately: both callers
/// (the same-node webhook path and the relayed owner-side executor)
/// need the same error-carrying line, and emitting it once at the
/// derivation site is what keeps log-based alerting from
/// double-counting a single transient failure.
pub(crate) async fn derive_current_voice(
    state: &WebSocketState,
    room_jid: &BareJid,
    full_jid: &FullJid,
) -> VoiceDerivation {
    // A room an enrolled host-grant scope manages is decided from its
    // grants first, on any replica: a participant whose account the grants
    // do not admit to the room's calls is no occupant for this purpose,
    // whether or not a room actor still seats it and whether or not this
    // process holds the actor. A token released before a revoke therefore
    // does not keep or regain a media session after it. Grants that cannot
    // be read are a failed lookup, which changes nothing.
    {
        use crate::permissions::host_grant::RoomGate;
        match state.deps.app_state.host_grants.room(room_jid).await {
            RoomGate::Unmanaged => {}
            RoomGate::Unavailable => {
                tracing::warn!(
                    kind = "host_grants_unavailable",
                    "could not read a managed room's grants for a live call participant",
                );
                return VoiceDerivation::LookupFailed;
            }
        }
    }
    let actor = match crate::server::routes::websocket::get_room_actor_result(state, room_jid).await
    {
        Ok(Some(actor)) => actor,
        Ok(None) => return VoiceDerivation::NoLocalRoomActor,
        Err(error) => {
            tracing::warn!(
                room = %room_jid,
                user = %full_jid.to_bare(),
                error = %error,
                "could not resolve MUC voice for a live call participant",
            );
            return VoiceDerivation::LookupFailed;
        }
    };
    match actor
        .ask(waddle_xmpp::muc::room_actor::GetOccupantVoice {
            jid: full_jid.clone(),
        })
        // Bounded for the same reason as the reconciler's identical
        // ask: a wedged room actor must not park an HTTP webhook
        // handler — or, on the relayed #1594 path, leak an owner-side
        // delegated relay task per LiveKit retry.
        .reply_timeout(waddle_xmpp::muc::ROOM_REGISTRY_REPLY_TIMEOUT)
        .await
    {
        Ok(Some(voice)) => VoiceDerivation::Occupant(voice),
        Ok(None) => VoiceDerivation::NotOccupant,
        Err(error) => {
            tracing::warn!(
                room = %room_jid,
                user = %full_jid.to_bare(),
                error = %error,
                "MUC voice lookup failed for a live call participant",
            );
            VoiceDerivation::LookupFailed
        }
    }
}

/// The side-effecting half of [`enforce_current_voice_grants`]: act
/// on an already-derived answer. Side effects happen only on an
/// authoritative derivation: a seated occupant gets their
/// voice-derived grants pushed, a confirmed non-occupant is evicted,
/// and every other derivation performs nothing.
pub(crate) fn apply_derived_enforcement(
    sfu: &std::sync::Arc<dyn waddle_sfu::SfuService>,
    room_jid: &BareJid,
    full_jid: &FullJid,
    derivation: VoiceDerivation,
) -> GrantEnforcement {
    match derivation {
        VoiceDerivation::Occupant(voice) => {
            tracing::debug!(
                room = %room_jid,
                user = %full_jid.to_bare(),
                "re-asserting SFU media grants from current MUC voice",
            );
            apply_voice_grants_via_sfu(sfu, room_jid, full_jid, voice);
            GrantEnforcement::Applied
        }
        VoiceDerivation::NotOccupant => {
            // A LOCAL room actor answered, so it owns this room and its
            // occupant set is authoritative, or the canonical grants of a
            // managed room do not admit the account: this participant is
            // in the SFU room while not being an occupant of the MUC.
            // Occupancy is the precondition for call participation, so
            // this is a stale-token join and must end. (Contrast the
            // absent-actor case, which proves nothing.)
            tracing::warn!(
                room = %room_jid,
                user = %full_jid.to_bare(),
                "LiveKit participant is not a MUC occupant; evicting from the call",
            );
            unregister_participant_via_sfu_ungated(sfu, room_jid, full_jid);
            GrantEnforcement::EvictedNonOccupant
        }
        VoiceDerivation::NoLocalRoomActor => GrantEnforcement::NoLocalRoomActor,
        VoiceDerivation::LookupFailed => GrantEnforcement::LookupFailed,
    }
}

/// Re-derive `full_jid`'s XEP-0045 voice from THIS process's room
/// actor and converge their live SFU media grants with it — the
/// shared enforcement core behind both the same-node
/// `participant_joined` webhook path and the owner side of the #1594
/// cross-node relay. Keeping both on one core is deliberate: the
/// relayed path must not be able to diverge from the local one (it
/// composes [`derive_current_voice`] and [`apply_derived_enforcement`]
/// with a claim re-check in between).
#[cfg(test)]
pub(crate) async fn enforce_current_voice_grants(
    state: &WebSocketState,
    room_jid: &BareJid,
    full_jid: &FullJid,
) -> GrantEnforcement {
    enforce_current_voice_grants_bound(state, room_jid, full_jid, None).await
}

pub(crate) async fn enforce_current_voice_grants_bound(
    state: &WebSocketState,
    room_jid: &BareJid,
    full_jid: &FullJid,
    binding_id: Option<waddle_sfu::CallBindingId>,
) -> GrantEnforcement {
    let derivation = derive_current_voice(state, room_jid, full_jid).await;
    let sfu = if let Some(manager) = state.deps.app_state.call_binding_manager() {
        let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
            return GrantEnforcement::SfuNotConfigured;
        };
        let Some(binding_id) = binding_id else {
            return GrantEnforcement::SfuNotConfigured;
        };
        if derivation == VoiceDerivation::NotOccupant {
            // An exact active incarnation is sufficient to persist the
            // confirmed authorization recheck even while its provider
            // handle is temporarily unavailable.
            match manager.read_active_binding(&call_id).await {
                Ok(Some(binding)) if binding.id == binding_id => {}
                Ok(_) => return GrantEnforcement::SfuNotConfigured,
                Err(_) => return GrantEnforcement::LookupFailed,
            }
            return match evict_bound_unauthorized_participant(
                manager, &call_id, binding_id, room_jid, full_jid,
            )
            .await
            {
                Ok(()) => GrantEnforcement::EvictedNonOccupant,
                Err(error) => {
                    tracing::warn!(room = %room_jid, %error, "could not persist stale-token eviction; retrying");
                    GrantEnforcement::LookupFailed
                }
            };
        }
        match manager.resolve_existing(&call_id).await {
            Ok(Some(binding)) if binding.id == binding_id => {}
            Ok(_) => return GrantEnforcement::SfuNotConfigured,
            Err(_) => return GrantEnforcement::LookupFailed,
        }
        manager
            .router()
            .bound_sfu(&call_id, binding_id)
            .map(|provider| provider.service.clone())
    } else {
        state.deps.protocol.sfu.clone()
    };
    let Some(sfu) = sfu else {
        return GrantEnforcement::SfuNotConfigured;
    };
    apply_derived_enforcement(&sfu, room_jid, full_jid, derivation)
}

/// Push every occupant's current XEP-0045 voice to the SFU after a
/// room-configuration change flipped `moderated`.
///
/// Flipping moderation re-decides voice for every seated visitor
/// without changing any role, and nothing else in the config path
/// touches an occupant, so without this the SFU keeps the pre-flip
/// grants: a visitor who just lost text voice would keep publishing.
///
/// Deliberately NOT filtered by the process-local participant registry.
/// Filtering would skip a visitor LiveKit still holds but this node has
/// lost track of (a reconnect after `participant_left`, reconciliation,
/// actor migration, or registration by another node), leaving them
/// publishing — the same fail-open that
/// [`waddle_sfu::SfuService::update_participant_capabilities`] is
/// documented to avoid. LiveKit maps an unknown participant to
/// `not_found`, which the admin client treats as success, so
/// over-pushing costs only a few no-op requests.
pub(crate) async fn converge_room_voice_after_moderation_flip(
    manager: Option<&Arc<CallBindingManager>>,
    legacy: Option<&Arc<dyn waddle_sfu::SfuService>>,
    actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    voices_from_recovered_snapshot: Option<&[(FullJid, Voice)]>,
) {
    if manager.is_none() && legacy.is_none() {
        return;
    }
    if let Some(voices) = voices_from_recovered_snapshot {
        let _ = converge_moderation_deltas(manager, legacy, room_jid, &[], voices).await;
        return;
    }
    let voices = match actor
        .ask(waddle_xmpp::muc::room_actor::OccupantVoices)
        // Bounded: a wedged room actor must not park the config-change
        // handler that is waiting on this convergence.
        .reply_timeout(waddle_xmpp::muc::ROOM_REGISTRY_REPLY_TIMEOUT)
        .await
    {
        Ok(voices) => voices,
        Err(error) => {
            // Security-relevant convergence: a silent skip leaves
            // occupants publishing against the new moderation policy.
            tracing::warn!(
                room = %room_jid,
                error = ?error,
                "could not read occupant voices after a moderation flip; \
                 live media grants now lag the room configuration",
            );
            return;
        }
    };
    let _ = converge_moderation_deltas(manager, legacy, room_jid, &[], &voices).await;
}

/// Mirror a members-only enforcement sweep (XEP-0045 status 322) onto
/// the SFU: an ejection ends room membership, so it must end call
/// participation, and a surviving occupant who lost voice must lose
/// publish rights.
pub(crate) async fn converge_members_only_sweep(
    manager: Option<&Arc<CallBindingManager>>,
    sfu: Option<&Arc<dyn waddle_sfu::SfuService>>,
    room_jid: &BareJid,
    applied: &waddle_xmpp::muc::room_actor::AdminItemsApplied,
) {
    let _ = converge_moderation_deltas(
        manager,
        sfu,
        room_jid,
        &applied.removed_by_moderation,
        &applied.voice_changes,
    )
    .await;
}

/// Local-only teardown variant for the LiveKit webhook bridge. The
/// SFU's `participant_left` event is the acknowledgement that
/// LiveKit already removed the participant on its side — invoking
/// the full `unregister_participant_from_room` here would loop a
/// redundant `RemoveParticipant` admin call back to LiveKit (which
/// returns `not_found`, mapped to success, but the round-trip is
/// wasted and amplifies the race with quick rejoins). This helper
/// runs only the bookkeeping side.
pub(crate) fn note_participant_left_from_webhook(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    observed_sids: Option<&ObservedCallSids>,
) -> Option<TeardownDisposition> {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return None;
    };
    note_participant_left_by_call_id(state, &call_id, jid, observed_sids)
}

/// Session-scoped variant (#1608): the local bookkeeping applies only
/// when the registration's binding accepts `session` — atomic in the
/// registry, so a signaling-driven cleanup racing a same-identity
/// rebind cannot remove the NEW session. `session = None` keeps the
/// membership-scoped semantics.
pub(crate) fn note_participant_left_for_session(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    observed_sids: Option<&ObservedCallSids>,
    session: Option<&waddle_sfu::SessionBinding>,
) -> Option<waddle_sfu::SessionScopedTeardown> {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return None;
    };
    let sfu = state.deps.protocol.sfu.as_ref()?;
    let identity = Identity::from_jid(jid.clone());
    Some(sfu.note_participant_left_if_session_matches(&call_id, &identity, observed_sids, session))
}

/// Occupant-scoped variant of [`note_participant_left_for_session`] (#1703):
/// the connection-originated Muji clear presents its occupancy generation and
/// the registry decides atomically (a same-sid re-registration by a newer
/// generation is untouched).
pub(crate) fn note_participant_left_for_occupant(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    observed_sids: Option<&ObservedCallSids>,
    occupant: OccupancySessionGeneration,
    unbound: waddle_sfu::UnboundOccupantPolicy,
    session: Option<&waddle_sfu::SessionBinding>,
) -> Option<waddle_sfu::SessionScopedTeardown> {
    let Ok(call_id) = CallId::try_new(room_jid.to_string()) else {
        return None;
    };
    let sfu = state.deps.protocol.sfu.as_ref()?;
    let identity = Identity::from_jid(jid.clone());
    Some(sfu.note_participant_left_if_occupant_matches(
        &call_id,
        &identity,
        observed_sids,
        occupant,
        unbound,
        waddle_sfu::SidEvidence::Presented(session),
    ))
}

/// Non-destructively validate and learn webhook SIDs before an async
/// MUC actor cleanup. Keeping membership intact until the actor step
/// succeeds preserves `room_finished`'s survivor recovery path when a
/// transient actor failure asks LiveKit to retry.
pub(crate) fn observe_participant_sids_from_webhook(
    state: &WebSocketState,
    room_jid: &BareJid,
    jid: &FullJid,
    observed_sids: Option<&ObservedCallSids>,
) -> Option<SidObservationDisposition> {
    let call_id = CallId::try_new(room_jid.to_string()).ok()?;
    let sfu = state.deps.protocol.sfu.as_ref()?;
    let identity = Identity::from_jid(jid.clone());
    Some(sfu.observe_call_participant_sids(
        &call_id,
        &identity,
        observed_sids,
        waddle_sfu::SidObservationDirection::Leave,
    ))
}

/// Raw-`CallId` variant of [`note_participant_left_from_webhook`] for
/// call ids that are NOT MUC room JIDs (#1128): 1:1 scoped ids
/// (`<initiator-bare>::<sid>`) deliberately fail the `BareJid` parse,
/// but their SFU registry entries and un-revoked JTIs still must be
/// cleaned when LiveKit reports the participant gone — otherwise a
/// crashed 1:1 peer lingers until reconciliation.
pub(crate) fn note_participant_left_by_call_id(
    state: &WebSocketState,
    call_id: &CallId,
    jid: &FullJid,
    observed_sids: Option<&ObservedCallSids>,
) -> Option<TeardownDisposition> {
    let sfu = state.deps.protocol.sfu.as_ref()?;
    let identity = Identity::from_jid(jid.clone());
    Some(sfu.note_participant_left(call_id, &identity, observed_sids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::routes::websocket::tests::{
        create_test_websocket_state, create_test_websocket_state_with_sfu, RecordingSfu,
    };
    use std::sync::Arc;
    use waddle_xmpp::muc::Occupant;
    use waddle_xmpp::{Affiliation, Role};

    #[test]
    fn deferred_occupant_departure_preserves_generation_without_binding() {
        let room: BareJid = "room@muc.example.com".parse().expect("room");
        let identity: FullJid = "alice@example.com/web".parse().expect("identity");
        let occupant = OccupancySessionGeneration::mint();
        for media_only in [false, true] {
            let intent = deferred_occupant_departure(
                CallId::try_new(room.to_string()).expect("call"),
                None,
                &room,
                &identity,
                occupant,
                None,
                media_only,
            );
            assert_eq!(intent.occupant, Some(occupant));
            assert_eq!(intent.binding_id, None);
            assert_eq!(
                intent.target,
                TeardownTarget::MucAuthorizationRecheck {
                    room_jid: room.clone(),
                    identity: identity.clone(),
                    cause: AuthorizationRecheckCause::VoluntaryDeparture,
                }
            );
        }
    }

    #[tokio::test]
    async fn unregister_is_no_op_when_no_sfu_is_configured() {
        // Pre-LiveKit deployments: protocol.sfu is None. The cleanup
        // path must remain a no-op so legacy installs aren't broken
        // by the teardown hook.
        let state = create_test_websocket_state().await;
        assert!(state.deps.protocol.sfu.is_none());
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        let alice: FullJid = "alice@example.com/web".parse().unwrap();
        // Should not panic, not write anywhere.
        unregister_participant_from_room_ungated(&state, &room, &alice).await;
    }

    #[tokio::test]
    async fn unregister_records_call_id_and_identity_on_the_sfu() {
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        let alice: FullJid = "alice@example.com/web".parse().unwrap();

        unregister_participant_from_room_ungated(&state, &room, &alice).await;

        let recorded = recorder.snapshot();
        assert_eq!(recorded.len(), 1, "exactly one teardown call expected");
        let (call_id, identity) = &recorded[0];
        assert_eq!(call_id.as_str(), "room@muc.example.com");
        assert_eq!(identity.as_livekit_identity(), "alice@example.com/web");
    }

    #[tokio::test]
    async fn unregister_is_idempotent_across_repeated_calls() {
        // Disconnect cleanup and graceful presence-unavailable may
        // both fire for the same `(room, jid)` if a tab close races
        // with an explicit leave. SfuService::unregister is
        // documented as idempotent — verify the helper passes
        // through the second call rather than short-circuiting,
        // since silently skipping would mask bugs in the SFU layer.
        let recorder = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(recorder.clone()).await;
        let room: BareJid = "room@muc.example.com".parse().unwrap();
        let alice: FullJid = "alice@example.com/web".parse().unwrap();

        unregister_participant_from_room_ungated(&state, &room, &alice).await;
        unregister_participant_from_room_ungated(&state, &room, &alice).await;

        let recorded = recorder.snapshot();
        assert_eq!(recorded.len(), 2, "both teardown calls reach the SFU");
        assert_eq!(recorded[0], recorded[1]);
    }

    #[cfg(feature = "test-support")]
    mod durable_moderation_fixture {
        use super::*;
        use crate::call_binding::ProviderDescriptor;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;
        use waddle_sfu::{
            AdminCallSite, ApiKey, ApiSecret, ListedRoom, LiveKitAdmin, LiveKitSfu,
            LiveParticipant, RoomOccupancy, SfuConfig, SfuError, TenantSfu, TurnHost,
            TurnSharedSecret, WebsocketUrl,
        };

        type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;
        #[derive(Default)]
        pub(super) struct RecoveryAdmin {
            pub(super) occupants: Mutex<Vec<LiveParticipant>>,
            pub(super) removals: Mutex<Vec<Identity>>,
            pub(super) updates: Mutex<Vec<(Identity, MediaCapabilities)>>,
            pub(super) fail_updates: AtomicBool,
        }
        impl LiveKitAdmin for RecoveryAdmin {
            fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn room_publications<'a>(
                &'a self,
                _: AdminCallSite,
                _: &'a CallId,
            ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
                panic!("unexpected call publication listing")
            }

            fn mute_published_track<'a>(
                &'a self,
                _: AdminCallSite,
                _: &'a CallId,
                _: &'a Identity,
                _: &'a waddle_sfu::TrackSid,
            ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
                panic!("unexpected track mute")
            }

            fn room_occupancy<'a>(
                &'a self,
                _site: AdminCallSite,
                _: &'a CallId,
            ) -> AdminFuture<'a, RoomOccupancy> {
                Box::pin(async {
                    Ok(RoomOccupancy {
                        waddle: self.occupants.lock().expect("occupants").clone(),
                        foreign: 0,
                    })
                })
            }
            fn remove_participant<'a>(
                &'a self,
                _site: AdminCallSite,
                _: &'a CallId,
                identity: &'a Identity,
            ) -> AdminFuture<'a, ()> {
                Box::pin(async move {
                    self.removals
                        .lock()
                        .expect("removals")
                        .push(identity.clone());
                    self.occupants
                        .lock()
                        .expect("occupants")
                        .retain(|p| &p.identity != identity);
                    Ok(())
                })
            }
            fn delete_room<'a>(
                &'a self,
                _site: AdminCallSite,
                _: &'a CallId,
            ) -> AdminFuture<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn update_participant<'a>(
                &'a self,
                _site: AdminCallSite,
                _: &'a CallId,
                identity: &'a Identity,
                capabilities: MediaCapabilities,
            ) -> AdminFuture<'a, ()> {
                Box::pin(async move {
                    self.updates
                        .lock()
                        .expect("updates")
                        .push((identity.clone(), capabilities));
                    if self.fail_updates.load(Ordering::SeqCst) {
                        return Err(SfuError::AdminCallFailed {
                            status: 503,
                            body: "fixture provider unavailable".into(),
                        });
                    }
                    Ok(())
                })
            }
        }
        pub(super) fn provider(
            endpoint: &str,
            admin: Arc<RecoveryAdmin>,
        ) -> (ProviderDescriptor, Arc<TenantSfu>) {
            let secret = || {
                ApiSecret::from_text("test-only-livekit-secret-at-least-32-bytes").expect("secret")
            };
            let config = SfuConfig {
                api_key: ApiKey::new("test-provider"),
                api_secret: secret(),
                webhook_api_key: None,
                webhook_secret: secret(),
                ws_url: WebsocketUrl::try_new(endpoint.parse().expect("URL")).expect("endpoint"),
                turn_host: TurnHost::new("turn.example.test"),
                turn_tls_port: 443,
                turn_udp_port: 3478,
                turn_shared_secret: TurnSharedSecret::from_text("test-only-turn"),
                token_ttl: chrono::Duration::seconds(60),
                turn_ttl: chrono::Duration::seconds(60),
            };
            let descriptor = ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key)
                .expect("descriptor");
            (
                descriptor,
                Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
                    config, admin,
                )))),
            )
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn healthy_bound_moderation_unregisters_immediately_without_recheck() {
        use self::durable_moderation_fixture::{provider, RecoveryAdmin};
        use crate::server::tenancy_bootstrap::TenantManifestSpec;
        use crate::test_support::websocket_state_with_durable_calls;

        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId":"example.com", "admins":[], "hostnames":["example.com"], "calls":{"enabled":true}
        })).expect("manifest");
        let room: BareJid = "healthy-eviction@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.to_string()).expect("call");
        let alice: FullJid = "alice@example.com/device".parse().expect("alice");
        let identity = Identity::from_jid(alice.clone());
        let admin = Arc::new(RecoveryAdmin::default());
        let (desc, provider) = provider("wss://healthy.example.test/", admin.clone());
        let (state, _, manager) =
            websocket_state_with_durable_calls(desc, provider.clone(), &manifest, None).await;
        let binding = manager.admit(&call, true).await.expect("initial binding");
        provider.service.register_call_participant(&call, &identity);

        converge_moderation_deltas_from_room_effect(
            Some(&manager),
            state.deps.protocol.sfu.as_ref(),
            &room,
            std::slice::from_ref(&alice),
            &[],
        )
        .await
        .expect("immediate healthy moderation");

        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        let rows = outbox.claim_due(16).await.expect("queued media work");
        assert_eq!(
            rows.len(),
            1,
            "room-effect source waits for its typed removal receipt"
        );
        assert_eq!(rows[0].intent.binding_id, Some(binding.id));
        assert!(matches!(
            rows[0].intent.target,
            TeardownTarget::RemovedParticipant {
                cause: ParticipantRemovalCause::Moderation,
                ..
            }
        ));
        assert!(provider
            .service
            .pending_participant_removals(&call, &identity)
            .is_empty());
        assert!(
            !provider.service.has_call_participant(&call, &identity),
            "healthy moderation must immediately clear the local media registration"
        );
        assert!(
            admin.removals.lock().expect("removals").is_empty(),
            "moderation effects cannot bypass the durable provider reservation"
        );
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_moderation_removes_untracked_live_participant_before_reconcile() {
        recheck_untracked_removal(QueuedRecheck::Moderation, false).await;
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_eviction_removes_untracked_live_participant_before_reconcile() {
        recheck_untracked_removal(QueuedRecheck::Eviction, false).await;
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_eviction_preserves_untracked_participant_who_rejoins() {
        recheck_untracked_removal(QueuedRecheck::Eviction, true).await;
    }

    /// What queued the recheck of a participant this node does not track.
    #[cfg(feature = "test-support")]
    #[derive(Clone, Copy)]
    enum QueuedRecheck {
        /// A kick or ban, through the room effect.
        Moderation,
        /// The webhook and periodic paths' eviction of a non-occupant.
        Eviction,
        /// A voice change, which removes nobody.
        VoiceChange,
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_moderation_preserves_untracked_participant_who_rejoins() {
        recheck_untracked_removal(QueuedRecheck::Moderation, true).await;
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_moderation_removes_participant_of_a_room_loaded_nowhere() {
        // #3725: a server restart (or an evicted room actor) leaves the room
        // loaded on no node when the queued recheck runs.
        recheck_removal(QueuedRecheck::Moderation, RoomAtRecheck::LoadedNowhere).await;
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_eviction_removes_participant_of_a_room_loaded_nowhere() {
        recheck_removal(QueuedRecheck::Eviction, RoomAtRecheck::LoadedNowhere).await;
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn bound_voice_change_waits_for_a_room_loaded_nowhere() {
        // Right after a restart no room is loaded; a participant whose voice
        // changed may still be entitled, so only a removal decides then.
        recheck_removal(QueuedRecheck::VoiceChange, RoomAtRecheck::LoadedNowhere).await;
    }

    /// Where the room is when the queued recheck runs.
    #[cfg(feature = "test-support")]
    enum RoomAtRecheck {
        Loaded { rejoins: bool },
        LoadedNowhere,
    }

    #[cfg(feature = "test-support")]
    async fn recheck_untracked_removal(via: QueuedRecheck, rejoins: bool) {
        recheck_removal(via, RoomAtRecheck::Loaded { rejoins }).await;
    }

    #[cfg(feature = "test-support")]
    async fn recheck_removal(via: QueuedRecheck, room_at_recheck: RoomAtRecheck) {
        use self::durable_moderation_fixture::{provider, RecoveryAdmin};
        use crate::server::tenancy_bootstrap::TenantManifestSpec;
        use crate::test_support::{
            drain_bound_call_teardown_at, websocket_state_with_durable_calls,
        };
        use waddle_sfu::LiveParticipant;
        use waddle_xmpp::muc::room_actor::Join;
        use waddle_xmpp::muc::room_registry_actor::CreateRoom;

        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId":"example.com", "admins":[], "hostnames":["example.com"], "calls":{"enabled":true}
        })).expect("manifest");
        let room: BareJid = "untracked-eviction@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.to_string()).expect("call");
        let alice: FullJid = "alice@example.com/device".parse().expect("alice");
        let identity = Identity::from_jid(alice.clone());
        let admin = Arc::new(RecoveryAdmin::default());
        let (desc, provider) = provider("wss://untracked.example.test/", admin.clone());
        let (state, _, manager) =
            websocket_state_with_durable_calls(desc, provider.clone(), &manifest, None).await;
        let binding = manager.admit(&call, true).await.expect("initial binding");
        admin
            .occupants
            .lock()
            .expect("occupants")
            .push(LiveParticipant {
                jti_hash: None,
                identity: identity.clone(),
                participant_sid: None,
                media_generation: None,
                binding_id: Some(binding.id),
                media_access: None,
            });
        assert!(!provider.service.has_call_participant(&call, &identity));
        let rejoins = matches!(room_at_recheck, RoomAtRecheck::Loaded { rejoins: true });
        let actor = match room_at_recheck {
            RoomAtRecheck::Loaded { .. } => Some(
                state
                    .room_registry_of(&room)
                    .ask(CreateRoom {
                        room_jid: room.clone(),
                        waddle_id: "fixture".into(),
                        channel_id: "fixture".into(),
                        config: waddle_xmpp::muc::RoomConfig::default(),
                    })
                    .await
                    .expect("room owner"),
            ),
            RoomAtRecheck::LoadedNowhere => None,
        };

        match via {
            QueuedRecheck::Moderation => converge_moderation_deltas_from_room_effect(
                Some(&manager),
                state.deps.protocol.sfu.as_ref(),
                &room,
                std::slice::from_ref(&alice),
                &[],
            )
            .await
            .expect("durable moderation"),
            QueuedRecheck::Eviction => {
                evict_bound_unauthorized_participant(&manager, &call, binding.id, &room, &alice)
                    .await
                    .expect("durable eviction")
            }
            QueuedRecheck::VoiceChange => converge_moderation_deltas_from_room_effect(
                Some(&manager),
                state.deps.protocol.sfu.as_ref(),
                &room,
                &[],
                &[(alice.clone(), Voice::Muted)],
            )
            .await
            .expect("durable voice change"),
        }

        if let (true, Some(actor)) = (rejoins, actor.as_ref()) {
            actor
                .ask(Join {
                    session: OccupancySessionGeneration::mint(),
                    nick: "alice".into(),
                    real_jid: alice,
                    role: Role::Participant,
                    affiliation: Affiliation::Member,
                })
                .await
                .expect("alice returned");
        }
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        drain_bound_call_teardown_at(&state, &outbox, crate::time::now_ms())
            .await
            .expect("drain moderation recheck");
        if rejoins {
            assert!(admin.removals.lock().expect("removals").is_empty());
            assert_eq!(
                *admin.updates.lock().expect("updates"),
                vec![(identity, MediaCapabilities::from_muc_voice(Voice::Voiced))]
            );
        } else if matches!(via, QueuedRecheck::VoiceChange) {
            assert!(admin.removals.lock().expect("removals").is_empty());
        } else {
            assert_eq!(*admin.removals.lock().expect("removals"), vec![identity]);
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn unavailable_bound_moderation_retains_eviction_and_rechecks_returned_occupant() {
        use self::durable_moderation_fixture::{provider, RecoveryAdmin};
        use crate::call_teardown_outbox::CallTeardownStatus;
        use crate::server::tenancy_bootstrap::TenantManifestSpec;
        use crate::test_support::{
            drain_bound_call_teardown_at, websocket_state_with_durable_calls,
            websocket_state_with_durable_calls_on_database,
        };
        use waddle_sfu::LiveParticipant;
        use waddle_xmpp::muc::room_actor::Join;
        use waddle_xmpp::muc::room_registry_actor::CreateRoom;

        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId":"example.com", "admins":[], "hostnames":["example.com"], "calls":{"enabled":true}
        })).expect("manifest");
        let room: BareJid = "eviction@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.to_string()).expect("call");
        let alice: FullJid = "alice@example.com/device".parse().expect("alice");
        let bob: FullJid = "bob@example.com/device".parse().expect("bob");
        let old_admin = Arc::new(RecoveryAdmin::default());
        let new_admin = Arc::new(RecoveryAdmin::default());

        let (desc, old) = provider("wss://old.example.test/", old_admin.clone());
        let (state, database, manager) =
            websocket_state_with_durable_calls(desc, old, &manifest, None).await;
        let binding = manager.admit(&call, true).await.expect("initial binding");
        *old_admin.occupants.lock().expect("occupants") = [&alice, &bob]
            .into_iter()
            .map(|jid| LiveParticipant {
                jti_hash: None,
                identity: Identity::from_jid(jid.clone()),
                participant_sid: None,
                media_generation: None,
                binding_id: Some(binding.id),
                media_access: None,
            })
            .collect();
        drop(manager);
        drop(state);

        // Restart with a different endpoint and without the historical
        // provider's handle. The moderation wrapper must still commit its
        // exact incumbent obligation instead of treating this as no SFU.
        let (desc, new) = provider("wss://replacement.example.test/", new_admin.clone());
        let (state, database, manager) = websocket_state_with_durable_calls_on_database(
            desc,
            new,
            &manifest,
            None,
            database,
            Duration::from_secs(60),
        )
        .await;
        assert!(manager.resolve_existing(&call).await.is_err());
        converge_moderation_deltas(
            Some(&manager),
            state.deps.protocol.sfu.as_ref(),
            &room,
            &[alice.clone(), bob.clone()],
            &[],
        )
        .await
        .expect("durable deferred moderation");
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        let rows = outbox.claim_due(16).await.expect("queued media work");
        assert_eq!(rows.len(), 2);
        for job in &rows {
            assert_eq!(job.intent.binding_id, Some(binding.id));
            assert!(matches!(
                &job.intent.target,
                TeardownTarget::MucAuthorizationRecheck { .. }
            ));
            outbox
                .release_claim(job)
                .await
                .expect("release inspection claim");
        }
        drop(outbox);
        drop(manager);
        drop(state);

        // Restore the exact old handle and a current actor. Bob has since
        // returned to the MUC, so the stale moderation delta must never
        // remove Bob's current media; Alice remains absent and is evicted.
        let (desc, old) = provider("wss://old.example.test/", old_admin.clone());
        let (state, _, manager) = websocket_state_with_durable_calls_on_database(
            desc,
            old,
            &manifest,
            None,
            database,
            Duration::from_secs(60),
        )
        .await;
        let actor = state
            .room_registry_of(&room)
            .ask(CreateRoom {
                room_jid: room.clone(),
                waddle_id: "fixture".into(),
                channel_id: "fixture".into(),
                config: waddle_xmpp::muc::RoomConfig::default(),
            })
            .await
            .expect("room owner");
        actor
            .ask(Join {
                session: OccupancySessionGeneration::mint(),
                nick: "bob".into(),
                real_jid: bob.clone(),
                role: Role::Participant,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("bob returned");
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        drain_bound_call_teardown_at(&state, &outbox, crate::time::now_ms() + 30_000)
            .await
            .expect("retry eviction");
        assert_eq!(
            *old_admin.removals.lock().expect("removals"),
            vec![Identity::from_jid(alice)]
        );
        assert!(new_admin.removals.lock().expect("removals").is_empty());
        for job in rows {
            assert_eq!(
                outbox
                    .find(&job.intent_id)
                    .await
                    .expect("row")
                    .expect("job")
                    .status,
                CallTeardownStatus::Done
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn unavailable_bound_voice_change_retries_current_grants_until_provider_confirms() {
        use self::durable_moderation_fixture::{provider, RecoveryAdmin};
        use crate::call_teardown_outbox::CallTeardownStatus;
        use crate::server::tenancy_bootstrap::TenantManifestSpec;
        use crate::test_support::{
            drain_bound_call_teardown_at, websocket_state_with_durable_calls,
            websocket_state_with_durable_calls_on_database,
        };
        use std::sync::atomic::Ordering;
        use waddle_sfu::LiveParticipant;
        use waddle_xmpp::muc::room_actor::{ConfigEffectPlan, Join, UpdateConfig};
        use waddle_xmpp::muc::room_registry_actor::CreateRoom;

        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId":"example.com", "admins":[], "hostnames":["example.com"], "calls":{"enabled":true}
        }))
        .expect("manifest");
        let room: BareJid = "voice-recheck@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.to_string()).expect("call");
        let alice: FullJid = "alice@example.com/device".parse().expect("alice");
        let alice_identity = Identity::from_jid(alice.clone());
        let old_admin = Arc::new(RecoveryAdmin::default());
        let new_admin = Arc::new(RecoveryAdmin::default());

        let (desc, old) = provider("wss://old.example.test/", old_admin.clone());
        let (state, database, manager) =
            websocket_state_with_durable_calls(desc, old, &manifest, None).await;
        let binding = manager.admit(&call, true).await.expect("initial binding");
        old_admin
            .occupants
            .lock()
            .expect("occupants")
            .push(LiveParticipant {
                jti_hash: None,
                identity: alice_identity.clone(),
                participant_sid: None,
                media_generation: None,
                binding_id: Some(binding.id),
                media_access: None,
            });
        drop(manager);
        drop(state);

        // Only voice changed; nobody was kicked. During the provider outage
        // the source room effect must retain an exact authorization recheck,
        // rather than acknowledge an empty batch of removal intents.
        let (desc, new) = provider("wss://replacement.example.test/", new_admin.clone());
        let (state, database, manager) = websocket_state_with_durable_calls_on_database(
            desc,
            new,
            &manifest,
            None,
            database,
            Duration::from_secs(60),
        )
        .await;
        assert!(manager.resolve_existing(&call).await.is_err());
        converge_moderation_deltas_from_room_effect(
            Some(&manager),
            state.deps.protocol.sfu.as_ref(),
            &room,
            &[],
            &[(alice.clone(), Voice::Muted)],
        )
        .await
        .expect("durable deferred voice change");
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        let rows = outbox.claim_due(16).await.expect("queued media work");
        assert_eq!(rows.len(), 1);
        let job = &rows[0];
        assert_eq!(job.intent.binding_id, Some(binding.id));
        assert_eq!(
            job.intent.target,
            TeardownTarget::MucAuthorizationRecheck {
                room_jid: room.clone(),
                identity: alice.clone(),
                cause: AuthorizationRecheckCause::VoiceConvergence,
            }
        );
        let intent_id = job.intent_id.clone();
        outbox
            .release_claim(job)
            .await
            .expect("release inspection claim");
        drop(outbox);
        drop(manager);
        drop(state);

        // The current room is unmoderated, so Alice's visitor role is voiced
        // again. Recovery must derive this latest voice rather than replay
        // the stale muted delta; a failed provider update must stay durable.
        let (desc, old) = provider("wss://old.example.test/", old_admin.clone());
        let (state, database, manager) = websocket_state_with_durable_calls_on_database(
            desc,
            old,
            &manifest,
            None,
            database,
            Duration::from_secs(60),
        )
        .await;
        let config = waddle_xmpp::muc::RoomConfig::default();
        let actor = state
            .room_registry_of(&room)
            .ask(CreateRoom {
                room_jid: room.clone(),
                waddle_id: "fixture".into(),
                channel_id: "fixture".into(),
                config: config.clone(),
            })
            .await
            .expect("room owner");
        actor
            .ask(Join {
                session: OccupancySessionGeneration::mint(),
                nick: "alice".into(),
                real_jid: alice.clone(),
                role: Role::Visitor,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("alice seated");
        assert_eq!(
            derive_current_voice(&state, &room, &alice).await,
            VoiceDerivation::Occupant(Voice::Voiced)
        );
        old_admin.fail_updates.store(true, Ordering::SeqCst);
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        drain_bound_call_teardown_at(&state, &outbox, crate::time::now_ms() + 30_000)
            .await
            .expect("first voice recheck");
        assert_eq!(
            *old_admin.updates.lock().expect("updates"),
            vec![(
                alice_identity.clone(),
                MediaCapabilities::from_muc_voice(Voice::Voiced)
            )]
        );
        let failed_attempt = outbox.find(&intent_id).await.expect("row").expect("job");
        assert_eq!(failed_attempt.status, CallTeardownStatus::Queued);
        assert_eq!(failed_attempt.attempt_count, 1);

        // Voice changes again before retry. The successful provider request
        // must enforce the latest muted grant and only then complete the job.
        actor
            .ask(UpdateConfig {
                config: waddle_xmpp::muc::RoomConfig {
                    moderated: true,
                    ..config
                },
                effect_plan: ConfigEffectPlan::DirectAudience,
            })
            .await
            .expect("moderate room");
        assert_eq!(
            derive_current_voice(&state, &room, &alice).await,
            VoiceDerivation::Occupant(Voice::Muted)
        );
        // Advance the exact provider settlement fence without sleeping
        // through its production quarantine interval.
        let conn = database.guard().await.expect("db");
        conn.execute(
            "UPDATE call_sfu_bindings SET provider_retry_after_ms=0 WHERE binding_id=?",
            crate::db_params![binding.id.to_string()],
        )
        .await
        .expect("settlement elapsed");
        drop(conn);
        old_admin.fail_updates.store(false, Ordering::SeqCst);
        drain_bound_call_teardown_at(
            &state,
            &outbox,
            failed_attempt.next_attempt_at_ms.expect("retry due"),
        )
        .await
        .expect("confirmed voice recheck");
        assert_eq!(
            *old_admin.updates.lock().expect("updates"),
            vec![
                (
                    alice_identity.clone(),
                    MediaCapabilities::from_muc_voice(Voice::Voiced)
                ),
                (
                    alice_identity,
                    MediaCapabilities::from_muc_voice(Voice::Muted)
                ),
            ]
        );
        assert_eq!(
            outbox
                .find(&intent_id)
                .await
                .expect("row")
                .expect("job")
                .status,
            CallTeardownStatus::Done
        );
        assert!(old_admin.removals.lock().expect("removals").is_empty());
        assert!(new_admin.removals.lock().expect("removals").is_empty());
        assert!(new_admin.updates.lock().expect("updates").is_empty());
        // The same obligation is necessary when credentials are loaded but
        // the provider's UpdateParticipant RPC can still fail. A successful
        // local handle lookup is not proof of media convergence.
        old_admin.fail_updates.store(true, Ordering::SeqCst);
        converge_moderation_deltas_from_room_effect(
            Some(&manager),
            state.deps.protocol.sfu.as_ref(),
            &room,
            &[],
            &[(alice, Voice::Muted)],
        )
        .await
        .expect("loaded provider voice still has durable confirmation work");
        assert_eq!(
            outbox
                .queue_stats()
                .await
                .expect("queue stats")
                .queued_count,
            1
        );
    }

    #[test]
    fn derive_room_voice_from_snapshot_reflects_current_moderation_setting() {
        let room_jid: BareJid = "room@muc.example.com".parse().unwrap();
        let mut room = waddle_xmpp::muc::MucRoom::new(
            room_jid,
            "waddle-id".to_string(),
            "channel-id".to_string(),
            waddle_xmpp::muc::RoomConfig::default(),
        );
        room.add_occupant(Occupant {
            real_jid: "alice@example.com/web".parse().unwrap(),
            nick: "alice".to_string(),
            role: Role::Participant,
            affiliation: Affiliation::Member,
            is_remote: false,
            home_server: None,
        });
        room.add_occupant(Occupant {
            real_jid: "bob@example.com/phone".parse().unwrap(),
            nick: "bob".to_string(),
            role: Role::Participant,
            affiliation: Affiliation::Member,
            is_remote: false,
            home_server: None,
        });

        let moderate = waddle_xmpp::muc::RoomConfig {
            moderated: true,
            ..waddle_xmpp::muc::RoomConfig::default()
        };
        let voices = derive_room_voice_from_snapshot(&room, &moderate);

        assert_eq!(voices.len(), 2);
        assert_eq!(
            voices[0],
            (
                "alice@example.com/web".parse().unwrap(),
                Role::Participant.voice(Moderation::from_moderated_flag(true))
            )
        );
        assert_eq!(
            voices[1],
            (
                "bob@example.com/phone".parse().unwrap(),
                Role::Participant.voice(Moderation::from_moderated_flag(true))
            )
        );
    }

    #[test]
    fn effective_voice_changes_last_write_wins_per_session() {
        let alice: FullJid = "alice@example.com/web".parse().unwrap();
        let bob: FullJid = "bob@example.com/web".parse().unwrap();
        let voice_changes = [
            (alice.clone(), Voice::Muted),
            (bob.clone(), Voice::Muted),
            (alice.clone(), Voice::Voiced),
        ];

        let fused = effective_voice_changes(&[], &voice_changes);

        assert_eq!(
            fused,
            vec![(&alice, Voice::Voiced), (&bob, Voice::Muted)],
            "the last moderation delta per session must win"
        );
    }

    #[test]
    fn effective_voice_changes_omit_removed_sessions() {
        let alice: FullJid = "alice@example.com/web".parse().unwrap();
        let bob: FullJid = "bob@example.com/web".parse().unwrap();
        let voice_changes = [(alice.clone(), Voice::Voiced), (bob.clone(), Voice::Muted)];

        let fused = effective_voice_changes(std::slice::from_ref(&alice), &voice_changes);

        assert_eq!(
            fused,
            vec![(&bob, Voice::Muted)],
            "removed sessions must never be re-granted voice in the same moderation batch"
        );
    }
}
