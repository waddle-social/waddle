//! Interpreter arm for [`OutboundEvent::BroadcastRoomSystemMessage`] (#414).
//!
//! Server-authored groupchat messages originating from the room bare
//! JID itself: pin/unpin events, future room-level notifications. The
//! arm:
//!
//! 1. Stamps a fresh XEP-0359 `<stanza-id by='room'/>` so the message
//!    can be referenced by clients (jump-to-from-pin-list).
//! 2. Checks room ownership and persists archivable messages via the
//!    groupchat archive helper. Transient messages only check for a tombstone.
//! 3. Routes a copy to every joined occupant (per-resource fan-out). In a
//!    room an enrolled host-grant scope manages, only to the occupants
//!    whose canonical grants allow reading the room, decided again after
//!    the archive write and asked again before each copy is routed.
//!    If live audience resolution fails after one retry, a transient
//!    message reports a delivery failure. An archived message stays
//!    available in the archive and skips live delivery.
//!
//! Bypasses the occupancy gate, rich-target validation, and extension
//! enrichment — the sender is the room itself.

use super::groupchat_archive::{has_groupchat_origin_tombstone, RoomArchiveFence};
use super::{
    archive_groupchat_message, debug, effects, resolve_room_claim_fence, route_to_connection, warn,
    ArchiveGroupchatOutcome, BareJid, Deps, GetRoom, GetRoomSnapshot, Jid, Message, RoomActor,
    RoomRegistryActor, Stanza,
};
use crate::ingress::RoomManifestSnapshot;
use kameo::actor::ActorRef;
use waddle_xmpp::muc::room_actor::RoomChainOccupant;
use waddle_xmpp::muc::room_registry_actor::CheckRoomActorClaim;
use waddle_xmpp::xep::xep0334::should_skip_storage;
use waddle_xmpp_core::xep0359::{add_stanza_id, StanzaId};

pub(super) async fn broadcast_room_system_message_event(
    deps: &Deps<'_>,
    room: BareJid,
    message: Box<Message>,
    recursion_depth: u8,
) -> Option<String> {
    broadcast_room_system_message_with_identity(deps, room, message, recursion_depth, None).await
}

pub(super) async fn broadcast_room_system_message_with_identity(
    deps: &Deps<'_>,
    room: BareJid,
    mut message: Box<Message>,
    recursion_depth: u8,
    identity: Option<StanzaId>,
) -> Option<String> {
    let Some(room_registry) = deps.rooms_of(&room) else {
        debug!(
            room = %room,
            "BroadcastRoomSystemMessage: no room_registry in Deps; skipping"
        );
        return None;
    };
    let room_actor = match room_registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .reply_timeout(std::time::Duration::from_secs(5))
        .await
    {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            debug!(
                room = %room,
                "BroadcastRoomSystemMessage: room not registered; dropping"
            );
            return None;
        }
        Err(error) => {
            warn!(
                room = %room,
                error = ?error,
                "BroadcastRoomSystemMessage: room registry lookup failed; dropping"
            );
            deps.effects
                .fail_plan(effects::PlanFailure::RoomSnapshotUnavailable);
            return None;
        }
    };

    // The system message has `from = room@conf` (bare). The room
    // snapshot query is keyed by a full JID for the sender-occupancy
    // calculation; we don't need that here, so we synthesize a sender
    // full JID purely for the snapshot RPC. The snapshot's occupant
    // list is independent of the sender argument.
    let synthetic_sender = match room.clone().with_resource_str("__system__") {
        Ok(s) => s,
        Err(error) => {
            warn!(
                room = %room,
                ?error,
                "BroadcastRoomSystemMessage: failed to build synthetic sender; dropping"
            );
            return None;
        }
    };
    let snapshot = match room_actor
        .ask(GetRoomSnapshot {
            sender_jid: synthetic_sender.clone(),
        })
        .reply_timeout(std::time::Duration::from_secs(5))
        .await
    {
        Ok(snap) => snap,
        Err(error) => {
            warn!(
                room = %room,
                error = ?error,
                "BroadcastRoomSystemMessage: GetRoomSnapshot failed; dropping"
            );
            deps.effects
                .fail_plan(effects::PlanFailure::RoomSnapshotUnavailable);
            return None;
        }
    };

    // A room an enrolled host-grant scope manages archives its own message
    // like any other, but delivers it only to occupants whose canonical
    // grants allow reading the room: the actor's roster may still seat an
    // occupant whose grant was revoked. When that cannot be decided nothing
    // is archived or sent, and the caller's own retry applies.
    if system_message_audience(deps, &room, &snapshot.occupants)
        .await
        .is_none()
    {
        deps.effects
            .fail_plan(effects::PlanFailure::RoomSnapshotUnavailable);
        return None;
    }

    // Stamp a canonical XEP-0359 `<stanza-id by='room'/>` so the
    // message is uniquely addressable in MAM and from clients.
    let stanza_id = match identity {
        Some(identity) if identity.by == *room => identity.id,
        Some(_) => {
            deps.effects
                .fail_plan(effects::PlanFailure::InvalidSystemMessage);
            return None;
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    add_stanza_id(
        &mut message,
        &StanzaId::new(stanza_id.clone(), Jid::from(room.clone())),
    );
    // XEP-0421 §Business Rules: "The <occupant-id> element MUST be attached
    // to every message ... sent by a MUC." A room-authored message has no
    // occupant, so it carries the room's own id; the archive row keeps it
    // for MAM replay.
    match deps.web_socket_state {
        Some(state) => {
            waddle_xmpp::xep::xep0421::set_occupant_id_on_message(
                &mut message,
                &waddle_xmpp::xep::xep0421::generate_room_occupant_id(
                    &room,
                    &state.deps.occupant_id_secret,
                ),
            );
        }
        None => warn!(
            room = %room,
            "BroadcastRoomSystemMessage: no websocket state in Deps; room occupant-id not stamped"
        ),
    }

    let skip_storage = should_skip_storage(&message);
    if let Some(mam_storage) = deps.mam_of(&room) {
        if !skip_storage && !room_claim_is_current(deps, &room_registry, &room_actor, &room).await {
            return None;
        }
        let fence = resolve_room_claim_fence(deps, &room).await;

        if deps.effects.is_planning()
            && matches!(
                deps.effects.room_execution(),
                super::effects::RoomExecutionPath::None
            )
        {
            let requirement = match &fence {
                RoomArchiveFence::Unfenced => super::effects::room::RoomFenceRequirement::Unfenced,
            };
            deps.effects
                .set_room_execution(super::effects::RoomExecutionPath::Local {
                    room: room.clone(),
                    client_origin: None,
                    fence: requirement,
                    snapshot_generation: snapshot.admission_revision,
                    manifest_snapshot: Some(Box::new(RoomManifestSnapshot::from(&snapshot))),
                });
        }

        // System messages have no occupant sender or correction window.
        let outcome = if skip_storage {
            match has_groupchat_origin_tombstone(&*mam_storage, &room, &message, &stanza_id).await {
                Ok(true) => ArchiveGroupchatOutcome::TombstoneHit,
                Ok(false) => ArchiveGroupchatOutcome::Skipped,
                Err(error) => {
                    warn!(%room, %error, "could not check room system message for a tombstone");
                    deps.effects
                        .fail_plan(effects::PlanFailure::TombstoneReplaySnapshotRead);
                    return None;
                }
            }
        } else if deps.effects.is_planning() {
            super::groupchat_archive::archive_groupchat_message_with_effects(
                Some(deps),
                &mam_storage,
                &room,
                &message,
                0,
                &fence,
                None,
            )
            .await
        } else {
            archive_groupchat_message(&mam_storage, &room, &message, 0, &fence, None).await
        };
        match outcome {
            ArchiveGroupchatOutcome::Stored(result) => {
                let sequence = deps.ingress_effect_capture.as_ref().map_or(0, |capture| {
                    system_archive_sequence(&capture.snapshot().intents, &room)
                });
                deps.capture_intent(
                    waddle_xmpp::ingress::IngressEffectIntent::SystemMessageArchive {
                        sequence,
                        archive: room.clone(),
                        stanza_id: waddle_xmpp_core::xep0359::StanzaId::new(
                            result.stored_id.clone(),
                            jid::Jid::from(room.clone()),
                        ),
                        by: room.clone(),
                        archived_at: result.archived_at,
                        ordinal: None,
                    },
                );
                debug!(
                    room = %room,
                    stanza_id = %result.stored_id,
                    "BroadcastRoomSystemMessage: archived"
                );
            }
            ArchiveGroupchatOutcome::TombstoneHit => {
                debug!(
                    room = %room,
                    "BroadcastRoomSystemMessage: message matched a tombstone; dropping"
                );
                return None;
            }
            ArchiveGroupchatOutcome::Skipped if !skip_storage => debug!(
                room = %room,
                "BroadcastRoomSystemMessage: archive helper declined"
            ),
            ArchiveGroupchatOutcome::Skipped => {}
            ArchiveGroupchatOutcome::OwnershipLost => {
                warn!(
                    room = %room,
                    "BroadcastRoomSystemMessage: fenced archive write observed ownership \
                     loss; dropping system message entirely (not archived, not fanned out)"
                );
                return None;
            }
        }
    }

    // Match `serialize_groupchat_stanza_xml`: the archive freezes a source
    // without a destination, then each live/rebuilt occupant copy sets its own.
    let mut frozen_message = (*message).clone();
    frozen_message.to = None;
    let system_message = match waddle_xmpp::ingress::StoredMessagePayload::try_new(frozen_message) {
        Ok(payload) => payload,
        Err(error) => {
            warn!(room = %room, ?error, "could not freeze room system message");
            deps.effects
                .fail_plan(effects::PlanFailure::InvalidSystemMessage);
            return None;
        }
    };

    let audience = match delivery_audience(deps, &room, &snapshot.occupants).await {
        Some(audience) => audience,
        None if skip_storage => return None,
        None => {
            if UNDELIVERED.due() {
                warn!(
                    kind = "audience_undecided",
                    "room system message live delivery skipped because the room's grants \
                     could not be read"
                );
            }
            SystemMessageAudience::default()
        }
    };
    if !room_claim_is_current(deps, &room_registry, &room_actor, &room).await {
        return None;
    }

    // Fan out to every joined occupant. One `RouteToConnection`
    // per occupant full JID with the message's `to` set to that
    // occupant's full JID, matching `ReflectorHandler`'s
    // per-recipient personalization. Without this, downstream
    // recipient-pass logic (incoming-blocking, archive, inbox) sees
    // a stanza addressed to the room bare JID and may misroute.
    let mut occupants = Vec::with_capacity(audience.occupants.len());
    for occupant in audience.occupants {
        let mut copy = (*message).clone();
        copy.to = Some(Jid::from(occupant.full_jid.clone()));
        route_to_connection(
            deps,
            Jid::from(occupant.full_jid.clone()),
            Box::new(Stanza::Message(copy)),
            recursion_depth,
            None,
        )
        .await;
        occupants.push(occupant);
    }
    if !occupants.is_empty() {
        let room_generation = snapshot
            .claim_fence
            .as_ref()
            .and_then(|fence| u64::try_from(fence.epoch.0).ok())
            .map(waddle_xmpp::ingress::EntityGeneration::from_storage)
            .unwrap_or(waddle_xmpp::ingress::EntityGeneration::INITIAL);
        deps.capture_intent(
            waddle_xmpp::ingress::IngressEffectIntent::RouteMucSystemBroadcast {
                room: room.clone(),
                occupants: occupants
                    .iter()
                    .map(|occupant| occupant.full_jid.clone())
                    .collect(),
                room_generation,
                system_message: Some(system_message),
                route_identity: waddle_xmpp::ingress::EffectMessageIdentity::stanza(StanzaId::new(
                    stanza_id.clone(),
                    Jid::from(room.clone()),
                )),
            },
        );
    }
    Some(stanza_id)
}

async fn room_claim_is_current(
    deps: &Deps<'_>,
    registry: &ActorRef<RoomRegistryActor>,
    actor: &ActorRef<RoomActor>,
    room: &BareJid,
) -> bool {
    let failure = match registry
        .ask(CheckRoomActorClaim {
            room_jid: room.clone(),
            actor_id: actor.id(),
        })
        .reply_timeout(std::time::Duration::from_secs(5))
        .await
    {
        Ok(true) => return true,
        Ok(false) => {
            warn!(%room, "room system message dropped because the actor's claim is stale");
            effects::PlanFailure::RoomClaimStale
        }
        Err(error) => {
            warn!(%room, ?error, "could not confirm the room system message actor's claim");
            effects::PlanFailure::OwnershipLookup
        }
    };
    deps.effects.fail_plan(failure);
    false
}

/// The occupants a room's own message is delivered to.
#[derive(Default)]
struct SystemMessageAudience<'o> {
    occupants: Vec<&'o RoomChainOccupant>,
}

/// At most one warning a minute when an archivable message skips live
/// delivery because its audience is undecided. Logs only the failure kind.
static UNDELIVERED: crate::permissions::host_grant::RateLimitedWarning =
    crate::permissions::host_grant::RateLimitedWarning::new();

/// How many times to try reading the live delivery audience.
const DELIVERY_AUDIENCE_READS: usize = 2;

/// Resolve the live audience after the archive or tombstone check. Retry
/// once if the first read is unavailable. `None` means both reads failed.
async fn delivery_audience<'o>(
    deps: &Deps<'_>,
    room: &BareJid,
    occupants: &'o [RoomChainOccupant],
) -> Option<SystemMessageAudience<'o>> {
    for _ in 0..DELIVERY_AUDIENCE_READS {
        if let Some(audience) = system_message_audience(deps, room, occupants).await {
            return Some(audience);
        }
    }
    None
}

/// The occupants a room's own message is delivered to: every seated
/// occupant. `None` when the interpreter holds no WebSocket state, whose
/// host-grant gate is the only way to tell whether a scope manages the room.
async fn system_message_audience<'o>(
    deps: &Deps<'_>,
    room: &BareJid,
    occupants: &'o [RoomChainOccupant],
) -> Option<SystemMessageAudience<'o>> {
    use crate::permissions::host_grant::RoomGate;
    let state = deps.web_socket_state?;
    match state.deps.app_state.host_grants.room(room).await {
        RoomGate::Unmanaged => Some(SystemMessageAudience {
            occupants: occupants.iter().collect(),
        }),
        RoomGate::Unavailable => None,
    }
}

fn system_archive_sequence(
    intents: &[waddle_xmpp::ingress::IngressEffectIntent],
    room: &BareJid,
) -> u32 {
    let count = intents
        .iter()
        .filter(|intent| {
            matches!(intent,
                waddle_xmpp::ingress::IngressEffectIntent::SystemMessageArchive { archive, .. }
                    if archive == room
            )
        })
        .count();
    u32::try_from(count).expect("ingress capture has a bounded intent count")
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    #[test]
    fn generated_archive_sequences_are_distinct_and_room_scoped() {
        let room: BareJid = "room@conference.example.com".parse().expect("room");
        let other: BareJid = "other@conference.example.com".parse().expect("other room");
        let mut intents = Vec::new();
        for expected in 0..3 {
            let sequence = system_archive_sequence(&intents, &room);
            assert_eq!(sequence, expected);
            intents.push(
                waddle_xmpp::ingress::IngressEffectIntent::SystemMessageArchive {
                    sequence,
                    archive: room.clone(),
                    by: room.clone(),
                    stanza_id: StanzaId::new(uuid::Uuid::new_v4().to_string(), room.clone().into()),
                    archived_at: chrono::Utc::now(),
                    ordinal: None,
                },
            );
        }
        assert_eq!(system_archive_sequence(&intents, &other), 0);
    }
}
