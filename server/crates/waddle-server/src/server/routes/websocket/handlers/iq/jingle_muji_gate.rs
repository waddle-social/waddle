//! XMPP-native membership gate for XEP-0272 Muji-bearing Jingle IQ
//! requests.
//!
//! The pure IQ dispatcher
//! (`waddle_xmpp::protocol::handlers::jingle::JingleHandler`) cannot
//! itself enforce MUC membership — it is sans-I/O and has no handle
//! to the room registry. Without an upstream check, any
//! authenticated client could send a Muji `session-initiate` for an
//! arbitrary room JID (guessed, leaked, or scraped from another
//! room) and have the server mint a LiveKit JWT scoped to that
//! room. The JWT lets the attacker connect to the SFU room directly
//! even if the MUC affiliation/role rules would have rejected a
//! regular XEP-0045 join.
//!
//! This gate runs immediately before sans-I/O IQ dispatch on the
//! `urn:xmpp:jingle:1` namespace WHEN the embedded `<jingle/>`
//! carries a `<muji xmlns='urn:xmpp:jingle:muji:0'/>` child. For
//! `session-initiate` it asks the room actor whether `full_jid` is
//! a current occupant; if not, the gate short-circuits with
//! `<forbidden/>` and the SFU is never touched.
//! `session-terminate` is intentionally not membership-gated —
//! `unregister` on the SFU is idempotent and harmless, and an
//! over-eager leave from a non-occupant is benign cleanup. Every
//! other Muji Jingle action is membership-gated, because ongoing
//! session negotiation and transport changes are valid only while the
//! sender is still a participant in the referenced MUC. Terminate is
//! still checked for room LOCALITY (#1445), because the matching
//! initiate registered the participant on the room-owning node and
//! the terminate has to reach that same node to undo it.
//!
//! Replaces the legacy `muc_call_gate.rs` (which gated the
//! `urn:waddle:muc-call:0` `<request-join>` IQ surface).

use jid::{BareJid, FullJid};
use waddle_sfu::MediaCapabilities;
use waddle_xmpp::muc::room_actor::GetOccupantVoice;
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::telemetry::attributes::{CallSignalEvent, SfuDenialReason, TenantLabel};
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0272::{find_muji, Muji};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{Action, Jingle};
use xmpp_parsers::stanza_error::StanzaError;

use super::super::super::call_signaling_telemetry::{
    account_tenant_label, record_call_signal, record_sfu_token_denial, CallSignalTarget,
};
use super::super::super::cleanup::get_room_actor_result;
use super::super::super::WebSocketState;
use super::errors::{
    bad_request_iq_error, conflict_iq_error, forbidden_iq_error, internal_server_error_iq_error,
};
use super::get_managed_channel_for_room;

/// Outcome of the Muji Jingle membership gate.
///
/// `Allow` means the IQ should continue to the sans-I/O dispatcher;
/// `Deny` carries a typed `StanzaError` the caller must serialize
/// into the IQ-error reply frame.
///
/// Authorization *produces* the grant: when the membership check ran,
/// `Allow` carries the [`MediaCapabilities`] derived from the
/// occupant's XEP-0045 role at authorization time, and the caller
/// threads them into the sans-I/O dispatch so the Jingle handler
/// mints the SFU token with exactly those grants. `None` means no
/// membership check applied (non-Jingle or 1:1 Jingle) — the Muji
/// mint path treats that as listen-only.
/// `RoomNotLocal` means no room actor lives in this process. That is
/// NOT a room-existence verdict: with multiple replicas the room actor
/// is claimed by exactly one node, so a perfectly live room looks
/// absent from every other replica (#1445). The caller decides —
/// relay the IQ to the claim-owning node when possible, or convert to
/// the terminal denial via [`deny_room_not_found`].
pub(super) enum GateOutcome {
    Allow {
        media_capabilities: Option<MediaCapabilities>,
    },
    Deny(Box<StanzaError>),
    RoomNotLocal {
        room_jid: BareJid,
    },
}

fn room_not_found_error() -> Box<StanzaError> {
    Box::new(forbidden_iq_error(
        "not an occupant of the requested room — join the MUC first",
    ))
}

/// The terminal `room_not_found` denial: no room actor here AND no
/// other node owns the room (or relay was impossible). Records the
/// SFU-token denial telemetry for Muji call setup, then produces the
/// exact `<forbidden/>` wire shape this path has always had.
pub(super) fn deny_room_not_found(
    room_jid: &BareJid,
    user: &BareJid,
    tenant: TenantLabel,
) -> Box<StanzaError> {
    record_sfu_token_denial(room_jid, user, SfuDenialReason::RoomNotFound, tenant);
    room_not_found_error()
}

/// The same terminal wire denial as [`deny_room_not_found`] without
/// recording SFU-token setup telemetry. Used for Muji actions that
/// are membership-gated but are not token-mint attempts.
pub(super) fn deny_room_not_found_without_setup_telemetry() -> Box<StanzaError> {
    room_not_found_error()
}

/// `Allow` for stanzas the Muji membership gate does not apply to.
fn allow_ungated() -> GateOutcome {
    GateOutcome::Allow {
        media_capabilities: None,
    }
}

/// Why the gate is running.
///
/// A relayed Muji initiate passes the gate twice: once on the replica the
/// client is connected to and again on the room-owning replica. Only the first
/// is a distinct client signalling event, so the replay must not double-count
/// the associated call telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateInvocation {
    /// Directly from the client's connection.
    ClientOrigin,
    /// Re-run on the room owner, or revalidate after asynchronous preparation,
    /// without recording a second client signaling event.
    RelayedReplay,
    /// Revalidate after a durable negotiation was already counted by the
    /// pure Jingle handler. The held attempt accounts for any failure.
    PreparedRevalidate,
}

/// Run the membership pre-check for a Muji-bearing Jingle IQ.
///
/// Returns:
/// - `Allow` if the IQ is not a Muji-bearing `<jingle/>` (other
///   Jingle traffic — 1:1 calls — passes through unchanged), or if
///   the caller is a current occupant of the requested room.
/// - `Deny(forbidden)` if the IQ is a Muji Jingle action other than
///   `session-terminate` but the caller is not a current occupant of
///   the room.
/// - `Deny(bad_request)` if the `<muji room='…'/>` attribute is
///   missing or not a valid bare JID.
/// - `RoomNotLocal` if no room actor for the requested room lives in
///   this process — see [`GateOutcome::RoomNotLocal`].
pub(super) async fn verify_muji_jingle_request(
    state: &WebSocketState,
    full_jid: &FullJid,
    iq: &Iq,
    invocation: GateInvocation,
) -> GateOutcome {
    let Iq::Set { payload, .. } = iq else {
        return allow_ungated();
    };
    // Only Jingle IQs are interesting; let everything else through.
    if payload.ns() != NS_JINGLE || payload.name() != "jingle" {
        return allow_ungated();
    }
    // Without a `<muji/>` child this is a 1:1 Jingle — not our
    // gate.
    let Some(muji_elem) = find_muji(payload) else {
        return allow_ungated();
    };
    // A wire-shape rejection of a `session-initiate` is still a complete
    // call-setup attempt for the #1452 SLI: the gate short-circuits IQ
    // dispatch, so the Jingle handler's own attempt tracker never opens.
    // The action attribute is read directly because these branches fire
    // before (or because) the full `<jingle/>` parse is possible.
    let is_session_initiate = payload.attr("action") == Some("session-initiate");
    let reject_wire_shape = |description: &'static str| {
        if is_session_initiate && invocation != GateInvocation::PreparedRevalidate {
            waddle_xmpp::telemetry::call::record_call_setup_rejected(
                waddle_xmpp::telemetry::attributes::CallSetupFailureReason::BadRequest,
                account_tenant_label(state, full_jid.domain().as_str()),
            );
        }
        GateOutcome::Deny(Box::new(bad_request_iq_error(description)))
    };

    // Parse the Muji shape so we can read the room JID. Failure
    // here is a wire-shape error returned as `<bad-request/>`.
    let muji = match Muji::try_from(muji_elem) {
        Ok(m) => m,
        Err(_) => {
            return reject_wire_shape("Muji <muji/> child inside <jingle/> failed to parse");
        }
    };
    let Some(room_jid) = muji.room else {
        return reject_wire_shape("Muji <muji/> inside <jingle/> requires the 'room' attribute");
    };

    // Parse the surrounding Jingle to extract the action.
    let jingle = match Jingle::try_from(payload.clone()) {
        Ok(j) => j,
        Err(_) => {
            return reject_wire_shape("malformed <jingle/> stanza");
        }
    };
    let user = full_jid.to_bare();
    if invocation == GateInvocation::ClientOrigin {
        match jingle.action {
            Action::SessionInitiate => record_call_signal(
                CallSignalEvent::MujiJoin,
                &user,
                Some(CallSignalTarget::Room(&room_jid)),
            ),
            Action::SessionTerminate => record_call_signal(
                CallSignalEvent::MujiLeave,
                &user,
                Some(CallSignalTarget::Room(&room_jid)),
            ),
            _ => {}
        }
    }
    // `session-terminate` is not membership-gated (unregistering is
    // idempotent, and an over-eager leave from a non-occupant is
    // benign cleanup) — but since #1445 it still has to reach the
    // right NODE. A relayed initiate registers the participant in the
    // room owner's SFU registry, so a terminate executed on the
    // client's own replica would clear nothing there: the owner would
    // keep a phantom in-call participant, and because that phantom
    // keeps the call non-empty it would also suppress `DeleteRoom` for
    // everyone else. Report locality so the caller relays it to the
    // same node that holds the registration.
    if matches!(jingle.action, Action::SessionTerminate) {
        return match get_room_actor_result(state, &room_jid).await {
            Ok(Some(_)) => allow_ungated(),
            // Unclaimed rooms resolve to a local no-op the same way
            // they did before: the caller only relays when some other
            // node actually owns the room.
            Ok(None) => GateOutcome::RoomNotLocal { room_jid },
            // A lookup error (registry timeout, actor state lost,
            // ownership reconciliation in flight) is NOT evidence that
            // the room is local. Executing here on that basis is the
            // phantom-participant bug again: the registration lives on
            // the owner, and a local teardown would never clear it.
            //
            // On the client's own replica, report locality so the
            // caller at least attempts to reach the owner — and if the
            // relay cannot resolve one either, its terminate fallback
            // degrades to exactly the local execution this arm used to
            // do unconditionally, now with a WARN rather than in
            // silence.
            //
            Err(_) => GateOutcome::RoomNotLocal { room_jid },
        };
    }
    let outcome = verify_room_membership(
        state,
        full_jid,
        &room_jid,
        is_session_initiate && invocation != GateInvocation::PreparedRevalidate,
    )
    .await;
    // An archived room is closed to new activity: nobody starts or joins a
    // call in it. Leaving one that is still winding down is not refused.
    if is_session_initiate && matches!(outcome, GateOutcome::Allow { .. }) {
        match room_is_archived(state, &room_jid).await {
            Some(false) => {}
            Some(true) => {
                return GateOutcome::Deny(Box::new(
                    waddle_xmpp::protocol::room::errors::room_archived_error(),
                ));
            }
            None => {
                return GateOutcome::Deny(Box::new(internal_server_error_iq_error(
                    "could not read the room; please retry",
                )));
            }
        }
    }
    outcome
}

/// Whether the room `room_jid` is archived (`urn:waddle:meeting:0`): its
/// catalog row says so, or its locally loaded actor does. The row knows
/// first when another node archived the room. `None` when either could not
/// be read, which is not "open".
async fn room_is_archived(state: &WebSocketState, room_jid: &BareJid) -> Option<bool> {
    let channel = get_managed_channel_for_room(state, room_jid).await.ok()?;
    if channel.is_some_and(|channel| channel.archived) {
        return Some(true);
    }
    let Some(actor) = get_room_actor_result(state, room_jid).await.ok()? else {
        return Some(false);
    };
    let config = actor
        .ask(waddle_xmpp::muc::room_actor::GetConfig)
        .await
        .ok()?;
    Some(config.archived)
}

/// When `iq` is a Muji-bearing Jingle `session-terminate`, return the
/// target MUC room JID so the websocket adapter can mirror the
/// LiveKit webhook's Muji-clear broadcast after the sans-I/O handler
/// unregisters the SFU participant.
pub(super) fn muji_session_terminate_room(iq: &Iq) -> Option<BareJid> {
    let Iq::Set { payload, .. } = iq else {
        return None;
    };
    if payload.ns() != NS_JINGLE || payload.name() != "jingle" {
        return None;
    }
    let muji_elem = find_muji(payload)?;
    let muji = Muji::try_from(muji_elem).ok()?;
    let room_jid = muji.room?;
    let jingle = Jingle::try_from(payload.clone()).ok()?;
    if !matches!(jingle.action, Action::SessionTerminate) {
        return None;
    }
    Some(room_jid)
}

/// Only typed Muji session-initiate requests may prepare provider state.
pub(super) fn muji_session_initiate_room(iq: &Iq) -> Option<BareJid> {
    let Iq::Set { payload, .. } = iq else {
        return None;
    };
    if payload.ns() != NS_JINGLE || payload.name() != "jingle" {
        return None;
    }
    let jingle = Jingle::try_from(payload.clone()).ok()?;
    if !matches!(jingle.action, Action::SessionInitiate) {
        return None;
    }
    relayed_muji_room(iq)
}

/// Capture before awaiting room authorization, so a concurrent replacement
/// registration cannot be overwritten after the authorization snapshot.
pub(super) async fn participant_registration_expectation(
    state: &WebSocketState,
    room: &BareJid,
    full_jid: &FullJid,
) -> Result<waddle_sfu::ParticipantRegistrationExpectation, Box<StanzaError>> {
    prepare_registration(state, room, full_jid, true).await
}

pub(super) async fn admitted_participant_registration_expectation(
    state: &WebSocketState,
    room: &BareJid,
    full_jid: &FullJid,
) -> Result<waddle_sfu::ParticipantRegistrationExpectation, Box<StanzaError>> {
    prepare_registration(state, room, full_jid, false).await
}

async fn prepare_registration(
    state: &WebSocketState,
    room: &BareJid,
    full_jid: &FullJid,
    record_rejection: bool,
) -> Result<waddle_sfu::ParticipantRegistrationExpectation, Box<StanzaError>> {
    let prepared = async {
        let sfu = state
            .deps
            .protocol
            .sfu
            .as_ref()
            .ok_or(waddle_sfu::ParticipantPreparationError::ContextUnavailable)?;
        let call = waddle_sfu::CallId::try_new(room.to_string())
            .map_err(|_| waddle_sfu::ParticipantPreparationError::ContextUnavailable)?;
        let identity = waddle_sfu::Identity::from_jid(full_jid.clone());
        sfu.prepare_participant_registration(&call, &identity).await
    }
    .await;
    prepared.map_err(|cause| {
        if record_rejection {
            waddle_xmpp::telemetry::call::record_call_setup_rejected(
                waddle_xmpp::telemetry::attributes::CallSetupFailureReason::MediaPreparationFailed,
                account_tenant_label(state, full_jid.domain().as_str()),
            );
        }
        tracing::warn!(room = %room, preparation_cause = ?cause,
            "Muji media preparation failed before token publication");
        Box::new(match cause {
            waddle_sfu::ParticipantPreparationError::Superseded => {
                conflict_iq_error("call setup was superseded by a newer signaling session")
            }
            _ => internal_server_error_iq_error("could not prepare media; please retry"),
        })
    })
}

/// Commit every displaced-media obligation before interpreting token-bearing
/// replies. Revalidate the minted grant and generation after the database wait;
/// a failure suppresses credentials and rolls back only this publication.
pub(super) async fn finalize_muji_publication(
    state: &WebSocketState,
    room: &BareJid,
    full_jid: &FullJid,
    generation: waddle_xmpp_core::OccupancySessionGeneration,
    registration: Option<waddle_sfu::ParticipantRegistrationExpectation>,
    granted: Option<MediaCapabilities>,
) -> Result<(), Box<StanzaError>> {
    let Some(sfu) = state.deps.protocol.sfu.as_ref() else {
        return Err(Box::new(internal_server_error_iq_error(
            "media service unavailable; please retry",
        )));
    };
    let call = waddle_sfu::CallId::try_new(room.to_string())
        .map_err(|_| Box::new(internal_server_error_iq_error("invalid media room")))?;
    let identity = waddle_sfu::Identity::from_jid(full_jid.clone());
    let rollback = || {
        if let Some(expected) = registration {
            let _ = sfu.rollback_participant_registration(&call, &identity, expected);
        }
    };
    // Snapshot, never take: a concurrent publication must see every older
    // obligation until a confirmed SQL commit. The detached reporter may be
    // processing the same receipt; outbox enqueueing is idempotent.
    for receipt in sfu.pending_media_retirements(&call, &identity) {
        if let Err(error) = crate::call_teardown_outbox::enqueue_for_call(
            state,
            crate::call_teardown_outbox::CallTeardownIntent::from(receipt.intent.clone()),
        )
        .await
        {
            tracing::warn!(room = %room, %error, "cannot acknowledge Muji publication before retirement is persisted");
            rollback();
            return Err(Box::new(internal_server_error_iq_error(
                "could not persist call setup; please retry",
            )));
        }
        sfu.acknowledge_media_retirement(&receipt);
    }
    // Database waits can outlive the role or connection that minted the held
    // JWT. Never release a credential carrying stale publish permissions.
    let error = match verify_room_membership(state, full_jid, room, false).await {
        GateOutcome::Allow { media_capabilities } if media_capabilities == granted => {
            current_muji_generation_error(state, room, full_jid, generation)
                .await
                .map(Box::new)
        }
        GateOutcome::Allow { .. } => Some(Box::new(forbidden_iq_error(
            "media permissions changed; retry call setup",
        ))),
        GateOutcome::Deny(error) => Some(error),
        GateOutcome::RoomNotLocal { .. } => Some(Box::new(internal_server_error_iq_error(
            "room ownership changed; retry call setup",
        ))),
    };
    if let Some(error) = error {
        rollback();
        return Err(error);
    }
    Ok(())
}

pub(super) fn muji_session_terminate_session(iq: &Iq) -> Option<waddle_sfu::SessionBinding> {
    let Iq::Set { payload, .. } = iq else {
        return None;
    };
    if payload.ns() != NS_JINGLE || payload.name() != "jingle" {
        return None;
    }
    find_muji(payload)?;
    let jingle = Jingle::try_from(payload.clone()).ok()?;
    if !matches!(jingle.action, Action::SessionTerminate) {
        return None;
    }
    waddle_sfu::SessionBinding::try_new(jingle.sid.0).ok()
}

async fn verify_room_membership(
    state: &WebSocketState,
    full_jid: &FullJid,
    room_jid: &BareJid,
    record_setup_denials: bool,
) -> GateOutcome {
    // No LOCAL room actor. That is not the same as "the room does not
    // exist": room actors are claimed by exactly one node, so on a
    // non-owning replica a live room's occupancy is simply elsewhere
    // (#1445 — this exact branch denied ~29% of production joins as
    // `room_not_found`). Surface `RoomNotLocal` and let the caller
    // relay to the claim owner or convert to the terminal denial.
    let actor = match get_room_actor_result(state, room_jid).await {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            return GateOutcome::RoomNotLocal {
                room_jid: room_jid.clone(),
            };
        }
        Err(error) => {
            tracing::debug!(room = %room_jid, error = %error, "Muji gate room lookup failed");
            if record_setup_denials {
                record_sfu_token_denial(
                    room_jid,
                    &full_jid.to_bare(),
                    SfuDenialReason::InternalError,
                    account_tenant_label(state, full_jid.domain().as_str()),
                );
            }
            // Telemetry records the true cause, but the wire error
            // stays `forbidden` — the exact shape this path produced
            // before the telemetry work; changing client-visible
            // retry semantics is out of scope here.
            return GateOutcome::Deny(Box::new(forbidden_iq_error(
                "not an occupant of the requested room — join the MUC first",
            )));
        }
    };

    match actor
        .ask(GetOccupantVoice {
            jid: full_jid.clone(),
        })
        .await
    {
        // Authorization produces the grant: the occupant's current
        // XEP-0045 voice decides the SFU media capabilities minted
        // into the LiveKit token. `GetOccupantVoice` resolves role and
        // room moderation in one round-trip so the answer is a single
        // consistent snapshot.
        Ok(Some(voice)) => match host_grant_call_participation(state, room_jid).await {
            Ok(()) => GateOutcome::Allow {
                media_capabilities: Some(MediaCapabilities::from_muc_voice(voice)),
            },
            Err(denial) => {
                if record_setup_denials {
                    record_sfu_token_denial(
                        room_jid,
                        &full_jid.to_bare(),
                        denial.reason,
                        account_tenant_label(state, full_jid.domain().as_str()),
                    );
                }
                GateOutcome::Deny(denial.error)
            }
        },
        Ok(None) => {
            if record_setup_denials {
                record_sfu_token_denial(
                    room_jid,
                    &full_jid.to_bare(),
                    SfuDenialReason::MembershipDenied,
                    account_tenant_label(state, full_jid.domain().as_str()),
                );
            }
            GateOutcome::Deny(Box::new(forbidden_iq_error(
                "not an occupant of the requested room — join the MUC first",
            )))
        }
        Err(_) => {
            if record_setup_denials {
                record_sfu_token_denial(
                    room_jid,
                    &full_jid.to_bare(),
                    SfuDenialReason::InternalError,
                    account_tenant_label(state, full_jid.domain().as_str()),
                );
            }
            // Actor ask flaked — this is a transient server-side
            // failure, not an authorization decision. RFC 6120
            // §8.3.3 maps "the server could not process the
            // request because of a misconfiguration or other
            // transient problem" to `<internal-server-error/>`
            // with `type='wait'`, which is also the conventional
            // retry hint to the client.
            GateOutcome::Deny(Box::new(internal_server_error_iq_error(
                "could not verify MUC membership; please retry",
            )))
        }
    }
}

/// Why a call in a room an enrolled host-grant scope manages was refused.
struct HostGrantCallDenial {
    reason: SfuDenialReason,
    error: Box<StanzaError>,
}

/// A call in a room an enrolled host-grant scope manages is participation
/// in the room: the caller's canonical grants must allow `send_message`,
/// whatever occupancy, role or voice the room actor still holds for them.
/// Every decision that leads to a minted token passes here: the setup on
/// either replica of a relayed initiate, and the re-check before the token
/// is released. The media capabilities minted into the token still follow
/// the voice the room actor mirrors, so the mirror can only narrow what
/// `send_message` allows. The later re-assertion and eviction of a live
/// participant's grants (the LiveKit webhook and the voice reconciler)
/// follow occupancy and voice only; they do not pass here.
async fn host_grant_call_participation(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<(), HostGrantCallDenial> {
    use crate::permissions::host_grant::RoomGate;
    match state.deps.app_state.host_grants.room(room_jid).await {
        RoomGate::Unmanaged => Ok(()),
        RoomGate::Unavailable => Err(HostGrantCallDenial {
            reason: SfuDenialReason::InternalError,
            error: Box::new(internal_server_error_iq_error(
                "could not verify MUC membership; please retry",
            )),
        }),
    }
}

/// Whether `generation` is the room's CURRENT occupancy generation for
/// `sender` (#1703). Used by both the relayed and the local Muji initiate
/// paths before a token is minted.
pub(super) async fn relayed_muji_generation_is_current(
    state: &WebSocketState,
    room: &jid::BareJid,
    sender: &jid::FullJid,
    generation: waddle_xmpp_core::OccupancySessionGeneration,
) -> Result<bool, ()> {
    let actor = crate::server::routes::websocket::get_room_actor_result(state, room)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let snapshot = actor.ask(GetSnapshot).await.map_err(|_| ())?;
    Ok(snapshot.room.session_generation(sender) == Some(generation))
}

/// Map the current-generation admission read into the same typed errors on
/// both adapters, including revalidation after provider preparation.
pub(super) async fn current_muji_generation_error(
    state: &WebSocketState,
    room: &BareJid,
    sender: &FullJid,
    generation: waddle_xmpp_core::OccupancySessionGeneration,
) -> Option<StanzaError> {
    match relayed_muji_generation_is_current(state, room, sender, generation).await {
        Ok(true) => None,
        Ok(false) => Some(forbidden_iq_error(
            "occupant session was replaced; rejoin before retrying",
        )),
        Err(()) => Some(internal_server_error_iq_error(
            "could not verify the current occupant session; please retry",
        )),
    }
}

pub(super) fn relayed_muji_room(iq: &xmpp_parsers::iq::Iq) -> Option<jid::BareJid> {
    let xmpp_parsers::iq::Iq::Set { payload, .. } = iq else {
        return None;
    };
    let muji = Muji::try_from(find_muji(payload)?).ok()?;
    muji.room
}

/// The `sid` of a Jingle IQ with the given `action` addressed to the
/// calls mixer of `domain`, when it carries no `<muji/>` child.
fn plain_mixer_jingle_sid(iq: &Iq, domain: &str, action: &str) -> Option<String> {
    let Iq::Set { payload, to, .. } = iq else {
        return None;
    };
    if payload.ns() != NS_JINGLE
        || payload.name() != "jingle"
        || payload.attr("action") != Some(action)
        || find_muji(payload).is_some()
        || to.as_ref()?.to_bare()
            != waddle_xmpp::protocol::handlers::jingle::calls_mixer_jid(domain)
    {
        return None;
    }
    payload.attr("sid").map(str::to_owned)
}

/// The `sid` of a plain (`<muji/>`-less) Jingle `session-terminate`
/// addressed to the calls mixer of `domain`.
pub(super) fn plain_mixer_terminate_sid(iq: &Iq, domain: &str) -> Option<String> {
    plain_mixer_jingle_sid(iq, domain, "session-terminate")
}

/// The `(sid, room)` of a Muji `session-initiate`.
pub(super) fn muji_initiate_session(iq: &Iq) -> Option<(String, BareJid)> {
    let room = muji_session_initiate_room(iq)?;
    let Iq::Set { payload, .. } = iq else {
        return None;
    };
    Some((payload.attr("sid")?.to_owned(), room))
}

/// `iq` with the `<muji room='...'/>` marker of the session's room added,
/// so a terminate that named its session by `sid` alone is handled exactly
/// like one that carried the room. Applied to the replica-local copy only;
/// the client's stanza is not altered on the wire.
pub(super) fn with_muji_room(iq: &Iq, room: &BareJid) -> Iq {
    let mut iq = iq.clone();
    if let Iq::Set { payload, .. } = &mut iq {
        payload.append_child(
            Muji {
                room: Some(room.clone()),
                ..Muji::default()
            }
            .to_element(),
        );
    }
    iq
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::routes::websocket::tests::create_test_websocket_state;
    use std::io;
    use std::sync::{Arc, Mutex};
    use waddle_xmpp::muc::room_actor::Join;
    use waddle_xmpp::muc::room_registry_actor::CreateInstantRoom;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::{Creator, MujiContent};
    use waddle_xmpp_core::{Affiliation, Role};
    use xmpp_parsers::jingle::{Content, ContentId, Creator as JingleCreator, SessionId};
    use xmpp_parsers::stanza_error::DefinedCondition;

    fn full(s: &str) -> FullJid {
        s.parse().expect("valid full jid")
    }

    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn muji_audio() -> Muji {
        Muji {
            room: Some("general@muc.example.com".parse().expect("valid bare jid")),
            preparing: false,
            contents: vec![MujiContent::new(
                "audio",
                Creator::Initiator,
                MediaKind::Audio,
            )],
        }
    }

    fn build_jingle_muji_iq(action: Action, sid: &str) -> Iq {
        let mut content = Content::new(JingleCreator::Initiator, ContentId("audio".into()));
        content.description = Some(xmpp_parsers::jingle::Description::Rtp(
            waddle_xmpp::xep::xep0167::opus_audio_description(),
        ));
        content.transport = Some(xmpp_parsers::jingle::Transport::Unknown(
            waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport::Request
                .to_element(),
        ));
        let mut jingle = Jingle::new(action, SessionId(sid.into()));
        jingle.initiator = Some(
            "alice@example.com"
                .parse()
                .expect("valid bare jid for initiator"),
        );
        jingle.contents.push(content);
        let mut elem: xmpp_parsers::minidom::Element = jingle.into();
        elem.append_child(muji_audio().to_element());
        Iq::Set {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("calls.example.com".parse().expect("valid mixer jid")),
            id: "j1".into(),
            payload: elem,
        }
    }

    async fn create_room_and_join(
        state: &WebSocketState,
        room: &BareJid,
        nick: &str,
        jid: &FullJid,
    ) {
        create_room_and_join_with_role(state, room, nick, jid, Role::Participant).await;
    }

    async fn create_room_and_join_with_role(
        state: &WebSocketState,
        room: &BareJid,
        nick: &str,
        jid: &FullJid,
        role: Role,
    ) {
        create_room_and_join_full(state, room, nick, jid, role, false).await;
    }

    /// `moderated` decides whether a `Visitor` actually lacks voice —
    /// XEP-0045 scopes the visitor/voice distinction to moderated
    /// rooms, so a devoice test MUST set it.
    async fn create_room_and_join_full(
        state: &WebSocketState,
        room: &BareJid,
        nick: &str,
        jid: &FullJid,
        role: Role,
        moderated: bool,
    ) {
        let actor = state
            .deps
            .protocol
            .room_registry
            .ask(CreateInstantRoom {
                room_jid: room.clone(),
            })
            .await
            .expect("create instant room")
            .actor_ref;
        if moderated {
            let config = actor
                .ask(waddle_xmpp::muc::room_actor::GetConfig)
                .await
                .expect("read room config");
            actor
                .ask(waddle_xmpp::muc::room_actor::UpdateConfig {
                    config: waddle_xmpp::muc::RoomConfig {
                        moderated: true,
                        ..config
                    },
                    effect_plan: waddle_xmpp::muc::room_actor::ConfigEffectPlan::DirectAudience,
                })
                .await
                .expect("set room moderated");
        }
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: nick.to_string(),
                real_jid: jid.clone(),
                role,
                affiliation: Affiliation::Member,
            })
            .await
            .expect("join");
    }

    #[tokio::test]
    async fn allow_when_caller_is_current_occupant() {
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        // Authorization produces the grant: a voiced occupant (role ≥
        // participant) is authorized with publish capabilities, but
        // not the LiveKit data channel (#1449 defect 10).
        let GateOutcome::Allow { media_capabilities } = outcome else {
            panic!("expected Allow");
        };
        let caps = media_capabilities.expect("membership check ran, so capabilities are derived");
        assert!(caps.can_publish && caps.can_subscribe);
        assert!(!caps.can_publish_data);
    }

    /// XEP-0045 voice semantics on the SFU boundary: a visitor in a
    /// MODERATED room is an occupant without voice, so the gate
    /// authorizes them with listen-only media capabilities —
    /// occupancy alone must never mint publish rights.
    #[tokio::test]
    async fn visitor_in_moderated_room_is_allowed_with_listen_only_capabilities() {
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        create_room_and_join_full(&state, &room, "alice", &alice, Role::Visitor, true).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Allow { media_capabilities } = outcome else {
            panic!("expected Allow");
        };
        let caps = media_capabilities.expect("membership check ran, so capabilities are derived");
        assert!(caps.is_listen_only(), "visitor grants are listen-only");
        assert!(caps.can_subscribe, "a visitor may still watch/listen");
    }

    /// The mirror image, and the reason the predicate takes moderation
    /// as an input: in an UNMODERATED room a visitor keeps voice
    /// (XEP-0045 §5.1.2 footnote), and Waddle's text gate lets them
    /// speak — so muting them on the SFU would contradict the room's
    /// own text policy.
    #[tokio::test]
    async fn visitor_in_unmoderated_room_keeps_publish_capabilities() {
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        create_room_and_join_full(&state, &room, "alice", &alice, Role::Visitor, false).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Allow { media_capabilities } = outcome else {
            panic!("expected Allow");
        };
        assert!(
            media_capabilities.expect("derived").can_publish,
            "an unmoderated room's visitor may speak in text, so they may publish media"
        );
    }

    /// A moderator passes the gate with publish capabilities — same
    /// grants as a participant; SFU-side moderation powers are
    /// deliberately out of scope (XMPP is the moderation plane).
    #[tokio::test]
    async fn moderator_occupant_is_allowed_with_publish_capabilities() {
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        create_room_and_join_with_role(&state, &room, "alice", &alice, Role::Moderator).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Allow { media_capabilities } = outcome else {
            panic!("expected Allow");
        };
        assert!(media_capabilities.expect("derived").can_publish);
    }

    #[tokio::test]
    async fn deny_when_caller_is_not_an_occupant() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        let mallory = full("mallory@example.com/laptop");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &mallory,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Deny(err) = outcome else {
            panic!("expected Deny");
        };
        assert_eq!(err.defined_condition, DefinedCondition::Forbidden);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn membership_denial_emits_warn_with_bare_jid_and_counter() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::WARN)
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        let mallory = full("mallory@example.com/laptop");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &mallory,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;

        assert!(matches!(outcome, GateOutcome::Deny(_)));
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.sfu_token.denied",
                &[("reason", "membership_denied")]
            ),
            Some(1)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.sfu_token.denied"),
            Some("1".to_string())
        );
        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        assert!(logs.contains("general@muc.example.com"), "{logs}");
        assert!(logs.contains("mallory@example.com"), "{logs}");
        assert!(logs.contains("membership_denied"), "{logs}");
        assert!(logs.contains("\"level\":\"WARN\""), "{logs}");
        assert!(logs.contains("SFU token request denied"), "{logs}");
        assert!(!logs.contains("mallory@example.com/laptop"), "{logs}");
    }

    /// #1452: a gate denial is a *complete* call-setup attempt — the
    /// sans-I/O Jingle handler never runs, so the gate must count the
    /// attempted/failed pair itself or `room_not_found` would show up
    /// as failures with no denominator. Since #1445 the gate reports
    /// `RoomNotLocal` and the CALLER decides whether that is terminal
    /// (no claim owner to relay to) — the telemetry lives in
    /// [`deny_room_not_found`], which every terminal site funnels
    /// through; this test drives that terminal mapping.
    #[tokio::test(flavor = "current_thread")]
    async fn room_not_found_denial_records_a_call_setup_failure() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");
        let iq = ghost_room_session_initiate_iq();

        let outcome =
            verify_muji_jingle_request(&state, &alice, &iq, GateInvocation::ClientOrigin).await;
        let GateOutcome::RoomNotLocal { room_jid } = outcome else {
            panic!("expected RoomNotLocal for a room with no local actor");
        };
        let error = deny_room_not_found(&room_jid, &alice.to_bare(), TenantLabel::UNKNOWN);
        assert_eq!(
            error.defined_condition,
            DefinedCondition::Forbidden,
            "terminal denial keeps the historical wire shape"
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.setup.attempted", &[]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum("waddle.call.setup.failed", &[("reason", "room_not_found")]),
            Some(1)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.setup.failed"),
            Some("1".to_string())
        );
        assert_eq!(
            metrics
                .counter_sum("waddle.call.setup.ok", &[])
                .unwrap_or(0),
            0
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn membership_denial_records_a_call_setup_failure() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        let mallory = full("mallory@example.com/laptop");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &mallory,
            &build_jingle_muji_iq(Action::SessionInitiate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;

        assert!(matches!(outcome, GateOutcome::Deny(_)));
        assert_eq!(
            metrics.counter_sum("waddle.call.setup.attempted", &[]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_sum(
                "waddle.call.setup.failed",
                &[("reason", "membership_denied")]
            ),
            Some(1)
        );
    }

    /// The denial log line must carry the bounded, non-PII correlation
    /// id derived from the room name — the join key the client Faro
    /// events and the LiveKit webhook logs also carry (#1452).
    #[tokio::test(flavor = "current_thread")]
    async fn denial_log_carries_the_call_correlation_id_and_not_the_room_hash_preimage() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::WARN)
                .with_writer(CaptureWriter(buffer.clone()))
                .finish(),
        );
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &ghost_room_session_initiate_iq(),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::RoomNotLocal { room_jid } = outcome else {
            panic!("expected RoomNotLocal for a room with no local actor");
        };
        deny_room_not_found(&room_jid, &alice.to_bare(), TenantLabel::UNKNOWN);

        let logs = String::from_utf8(buffer.lock().expect("capture buffer lock").clone())
            .expect("captured logs are UTF-8");
        let expected = waddle_sfu::CallCorrelationId::for_room_name(GHOST_ROOM).to_string();
        assert_eq!(expected.len(), waddle_sfu::CORRELATION_ID_HEX_LEN);
        assert!(logs.contains(&expected), "{logs}");
    }

    /// A Muji `session-initiate` whose single `<muji room='…'/>` names
    /// a room no actor has ever created, so the gate takes the
    /// `RoomNotFound` branch. Built from scratch rather than restamped
    /// on top of [`build_jingle_muji_iq`], which would leave two
    /// `<muji/>` children and have `find_muji` read the first one.
    fn ghost_room_session_initiate_iq() -> Iq {
        let mut content = Content::new(JingleCreator::Initiator, ContentId("audio".into()));
        content.description = Some(xmpp_parsers::jingle::Description::Rtp(
            waddle_xmpp::xep::xep0167::opus_audio_description(),
        ));
        content.transport = Some(xmpp_parsers::jingle::Transport::Unknown(
            waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport::Request
                .to_element(),
        ));
        let mut jingle = Jingle::new(
            Action::SessionInitiate,
            SessionId("ghost-room-initiate".into()),
        );
        jingle.initiator = Some("alice@example.com".parse().expect("valid bare jid"));
        jingle.contents.push(content);
        let mut elem: xmpp_parsers::minidom::Element = jingle.into();
        elem.append_child(
            Muji {
                room: Some(GHOST_ROOM.parse().expect("valid bare jid")),
                preparing: false,
                contents: muji_audio().contents,
            }
            .to_element(),
        );
        Iq::Set {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("calls.example.com".parse().expect("valid mixer jid")),
            id: "ghost-1".into(),
            payload: elem,
        }
    }

    /// A MUC room JID that no test ever creates a room actor for.
    const GHOST_ROOM: &str = "ghost-room@muc.example.com";

    /// #1445: local absence is NOT a room-existence verdict — the room
    /// actor may be claimed by another node. The gate must surface
    /// `RoomNotLocal` (so the caller can relay to the claim owner)
    /// instead of denying outright.
    #[tokio::test]
    async fn missing_room_actor_reports_room_not_local_instead_of_denying() {
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");

        let iq = ghost_room_session_initiate_iq();
        let outcome =
            verify_muji_jingle_request(&state, &alice, &iq, GateInvocation::ClientOrigin).await;
        let GateOutcome::RoomNotLocal { room_jid } = outcome else {
            panic!("expected RoomNotLocal");
        };
        assert_eq!(room_jid.to_string(), GHOST_ROOM);
    }

    #[tokio::test]
    async fn allow_for_session_terminate_without_membership_check() {
        // session-terminate is idempotent on the SFU; the gate must
        // let it through even from a non-occupant so a stuck client
        // can explicitly tell the server it has hung up. Membership is
        // deliberately NOT checked — only room locality is, and the
        // room actor exists locally here.
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        let mallory = full("mallory@example.com/laptop");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &mallory,
            &build_jingle_muji_iq(Action::SessionTerminate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        assert!(
            matches!(outcome, GateOutcome::Allow { .. }),
            "terminate is never membership-gated, even from a non-occupant"
        );
    }

    #[tokio::test]
    async fn deny_transport_info_when_caller_is_not_an_occupant() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        let mallory = full("mallory@example.com/laptop");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &mallory,
            &build_jingle_muji_iq(Action::TransportInfo, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Deny(err) = outcome else {
            panic!("expected transport-info from a non-occupant to be denied");
        };
        assert_eq!(err.defined_condition, DefinedCondition::Forbidden);
    }

    #[tokio::test]
    async fn allow_transport_info_when_caller_is_a_current_occupant() {
        let state = create_test_websocket_state().await;
        let room: BareJid = "general@muc.example.com".parse().unwrap();
        let alice = full("alice@example.com/web");
        create_room_and_join(&state, &room, "alice", &alice).await;

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::TransportInfo, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::Allow { media_capabilities } = outcome else {
            panic!("expected occupant transport-info to be allowed");
        };
        let caps = media_capabilities.expect("membership-gated actions derive capabilities");
        assert!(caps.can_publish && caps.can_subscribe);
    }

    /// #1445: a terminate for a room with no local actor must report
    /// locality rather than being executed here. The initiate
    /// registered the participant on the room owner, so a locally
    /// executed terminate would clear nothing there — leaving a
    /// phantom in-call participant that also suppresses `DeleteRoom`
    /// for every other occupant.
    #[tokio::test]
    async fn session_terminate_for_a_non_local_room_reports_room_not_local() {
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");

        let outcome = verify_muji_jingle_request(
            &state,
            &alice,
            &build_jingle_muji_iq(Action::SessionTerminate, "general@muc.example.com"),
            GateInvocation::ClientOrigin,
        )
        .await;
        let GateOutcome::RoomNotLocal { room_jid } = outcome else {
            panic!("expected RoomNotLocal so the caller relays the terminate");
        };
        assert_eq!(room_jid.to_string(), "general@muc.example.com");
    }

    #[tokio::test]
    async fn allow_for_non_jingle_namespace() {
        // The dispatcher's namespace fan-out invokes this gate on
        // every IQ; non-Jingle payloads must pass through. Defends
        // in depth in case the caller forgets to gate the fan-out.
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");

        let payload = xmpp_parsers::minidom::Element::builder(
            "query",
            "http://jabber.org/protocol/disco#info",
        )
        .build();
        let iq = Iq::Get {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("example.com".parse().expect("valid domain jid")),
            id: "d1".into(),
            payload,
        };
        let outcome =
            verify_muji_jingle_request(&state, &alice, &iq, GateInvocation::ClientOrigin).await;
        assert!(matches!(outcome, GateOutcome::Allow { .. }));
    }

    #[tokio::test]
    async fn allow_for_jingle_without_muji_child() {
        // 1:1 Jingle (no Muji) must NOT be gated — those go
        // straight to the JingleHandler's forwarding path.
        let state = create_test_websocket_state().await;
        let alice = full("alice@example.com/web");

        let mut content = Content::new(JingleCreator::Initiator, ContentId("audio".into()));
        content.description = Some(xmpp_parsers::jingle::Description::Rtp(
            waddle_xmpp::xep::xep0167::opus_audio_description(),
        ));
        content.transport = Some(xmpp_parsers::jingle::Transport::Unknown(
            waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport::Request
                .to_element(),
        ));
        let mut jingle = Jingle::new(Action::SessionInitiate, SessionId("c1".into()));
        jingle.initiator = Some("alice@example.com".parse().expect("valid bare jid"));
        jingle.contents.push(content);
        let payload: xmpp_parsers::minidom::Element = jingle.into();
        let iq = Iq::Set {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("bob@example.com/desktop".parse().expect("valid full jid")),
            id: "p2p".into(),
            payload,
        };
        let outcome =
            verify_muji_jingle_request(&state, &alice, &iq, GateInvocation::ClientOrigin).await;
        assert!(matches!(outcome, GateOutcome::Allow { .. }));
    }

    #[test]
    fn muji_session_terminate_room_extracts_target_room() {
        let room: BareJid = "general@muc.example.com".parse().expect("valid room");
        let iq = build_jingle_muji_iq(Action::SessionTerminate, "test-sid-terminate");
        assert_eq!(super::muji_session_terminate_room(&iq), Some(room));
    }

    #[test]
    fn muji_session_terminate_room_ignores_session_initiate() {
        let iq = build_jingle_muji_iq(Action::SessionInitiate, "test-sid-initiate");
        assert_eq!(super::muji_session_terminate_room(&iq), None);
    }
}
