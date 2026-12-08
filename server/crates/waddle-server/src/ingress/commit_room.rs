use super::submission::IngressSubmission;
use crate::ingress_uow::CanonicalMessageRepository;
use crate::ingress_uow::{IngressUowError, IngressUowTransaction};

/// What the admission coordinates ask of the stored room generation.
enum SnapshotFence<'a> {
    Unfenced,
    Stale,
    Check {
        room: &'a jid::BareJid,
        coordinates: waddle_xmpp::muc::durable::RoomCommittedCoordinates,
    },
}

fn snapshot_fence(submission: &IngressSubmission) -> SnapshotFence<'_> {
    use crate::server::routes::interpret::effects::room::RoomFenceRequirement;
    use crate::server::routes::interpret::effects::RoomExecutionPath;
    let RoomExecutionPath::Local {
        room,
        fence,
        manifest_snapshot: Some(snapshot),
        ..
    } = &submission.plan.room_execution
    else {
        return SnapshotFence::Unfenced;
    };
    match snapshot.coordinates {
        Some(coordinates) => SnapshotFence::Check { room, coordinates },
        None if matches!(fence, RoomFenceRequirement::Guarded(_)) => SnapshotFence::Stale,
        None => SnapshotFence::Unfenced,
    }
}

/// Admission coordinates fence the snapshot once. Later revisions do not revoke
/// the children of an already accepted manifest.
pub(crate) async fn assert_snapshot_coordinates(
    tx: &mut IngressUowTransaction<'_>,
    submission: &IngressSubmission,
) -> Result<(), IngressUowError> {
    match snapshot_fence(submission) {
        SnapshotFence::Unfenced => Ok(()),
        SnapshotFence::Stale => Err(IngressUowError::RoomGenerationStale),
        SnapshotFence::Check { room, coordinates } => {
            CanonicalMessageRepository::assert_room_snapshot(tx, room, coordinates).await
        }
    }
}

/// [`assert_snapshot_coordinates`] inside a synchronous write closure.
#[cfg(feature = "test-support")]
pub(crate) fn assert_snapshot_coordinates_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    submission: &IngressSubmission,
) -> Result<(), IngressUowError> {
    match snapshot_fence(submission) {
        SnapshotFence::Unfenced => Ok(()),
        SnapshotFence::Stale => Err(IngressUowError::RoomGenerationStale),
        SnapshotFence::Check { room, coordinates } => {
            CanonicalMessageRepository::assert_room_snapshot_in_write(tx, room, coordinates)
        }
    }
}

/// The stanza identity a room manifest is sealed under: the one the room
/// route of `room` among `intents` stamped. Without such a route there is
/// nothing to seal, and `seal` freezes no manifest.
fn manifest_stamp(
    intents: &[waddle_xmpp::ingress::IngressEffectIntent],
    room: &jid::BareJid,
) -> Option<waddle_xmpp_core::xep0359::StanzaId> {
    use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
    intents.iter().find_map(|intent| match intent {
        IngressEffectIntent::RouteMucGroupchat {
            room: saved,
            route_identity: EffectMessageIdentity::StanzaId(stamp),
            ..
        }
        | IngressEffectIntent::RouteMucSystemBroadcast {
            room: saved,
            route_identity: EffectMessageIdentity::StanzaId(stamp),
            ..
        } if saved == room => Some(stamp.clone()),
        _ => None,
    })
}

pub(super) fn seal_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    key: waddle_xmpp::ingress::MessageKey,
    submission: &IngressSubmission,
) -> Result<Option<super::FrozenRoomManifest>, IngressUowError> {
    use crate::ingress_uow::{CanonicalMessageRepository, EffectIntentRepository};
    use crate::server::routes::interpret::effects::room::RoomFenceRequirement;
    use crate::server::routes::interpret::effects::RoomExecutionPath;
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    if let Some(manifest) = envelope.room_manifest() {
        return Ok(Some(manifest.clone()));
    }
    let RoomExecutionPath::Local {
        room,
        fence,
        manifest_snapshot: Some(snapshot),
        ..
    } = &submission.plan.room_execution
    else {
        return Ok(None);
    };
    let intents = EffectIntentRepository::load_in_write(tx, key)?;
    let Some(stamp) = manifest_stamp(&intents, room) else {
        return Ok(None);
    };
    // Host-owned occupant copies are an intentional no-transport projection.
    // Freeze that original planner disposition rather than rediscovering it on replay.
    let mut snapshot = snapshot.clone();
    snapshot.host_no_transport = submission.plan.plan.iter().filter_map(|planned| {
        match &planned.effect {
            crate::server::routes::interpret::effects::Effect::External(
                crate::server::routes::interpret::effects::ExternalEffect::Delivery(
                    crate::server::routes::interpret::effects::delivery::ExternalDeliveryEffect::HostOwnedCopy { target, .. }
                )
            ) => Some(target.clone()),
            _ => None,
        }
    }).collect();
    let manifest = super::FrozenRoomManifest::build(
        key,
        room.clone(),
        stamp,
        &snapshot,
        match fence {
            RoomFenceRequirement::Guarded(fence) => Some(fence.clone()),
            RoomFenceRequirement::Unfenced => None,
        },
        &intents,
    )?;
    let envelope = envelope.with_room_manifest(manifest.clone())?;
    CanonicalMessageRepository::record_room_canonical_envelope_in_write(tx, key, &envelope)?;
    Ok(Some(manifest))
}

/// A sealed reflection is delivered by its ordinary keyed endpoint sink.
pub(super) fn prepare_sealed_plan(
    plan: &mut super::IngressPlan,
    manifest: &super::FrozenRoomManifest,
    initial_transient: &[super::EffectReceiptKey],
) {
    use crate::server::routes::interpret::effects::{
        Effect, ExternalEffect, PlanSuppressionPolicy,
    };
    plan.plan.retain_mut(|planned| {
        if let Effect::External(effect @ ExternalEffect::Delivery(_)) = &planned.effect {
            if child_receipts(effect, manifest).iter().any(|receipt| initial_transient.contains(receipt)) {
                let stanza = match effect {
                    ExternalEffect::Delivery(
                        super::effects::delivery::ExternalDeliveryEffect::RouteToPeer { stanza, .. }
                        | super::effects::delivery::ExternalDeliveryEffect::RelayFullJid { stanza, .. }
                        | super::effects::delivery::ExternalDeliveryEffect::QueueDetached { stanza, .. }
                        | super::effects::delivery::ExternalDeliveryEffect::HostOwnedCopy { stanza, .. }
                    ) => stanza.clone(),
                    _ => return false,
                };
                // Local planning resolves the sender through its resource sink;
                // relayed planning already returns a Frame. Both initial copies
                // have the same sender-stream lifetime after policy settlement.
                planned.effect = Effect::External(ExternalEffect::Frame(stanza));
                planned.suppression = PlanSuppressionPolicy::SenderOnly;
                return true;
            }
        }
        if let Effect::External(effect @ ExternalEffect::Frame(_)) = &planned.effect {
            if child_receipts(effect, manifest).iter().any(|receipt| initial_transient.contains(receipt)) {
                planned.suppression = PlanSuppressionPolicy::SenderOnly;
                return true;
            }
        }
        if matches!(&planned.effect, Effect::External(ExternalEffect::Frame(stanza))
            if matches!(stanza.as_ref(), waddle_xmpp::Stanza::Message(message) if message.type_ == xmpp_parsers::message::MessageType::Groupchat)) {
            let Some(delivery) = planned.reflection_delivery.take() else {
                let Some(target) = planned.host_frame_target.as_ref() else { return false; };
                let Effect::External(ExternalEffect::Frame(stanza)) = &planned.effect else { return false; };
                let waddle_xmpp::Stanza::Message(message) = stanza.as_ref() else { return false; };
                if message.to.as_ref().and_then(|jid| jid.try_as_full().ok()) != Some(target) {
                    return false;
                }
                let authorized = manifest.recorded_intents().iter().filter_map(super::reflection_dispatch::original_intent)
                    .any(|intent| {
                        let Ok(receipt) = super::receipt_key(&intent) else { return false; };
                        manifest.contains(&receipt, Some(target))
                            && super::receipts::external_receipts(std::slice::from_ref(&ExternalEffect::Frame(stanza.clone())), std::slice::from_ref(&intent))
                                .is_ok_and(|receipts| receipts.iter().flatten().any(|saved| saved == &receipt))
                    });
                if authorized { planned.suppression = PlanSuppressionPolicy::SenderOnly; }
                return authorized;
            };
            planned.effect = Effect::External(ExternalEffect::Delivery(*delivery));
        }
        let Effect::External(effect) = &planned.effect else { return true; };
        let receipts = child_receipts(effect, manifest);
        let authorized = if let Some(target) = super::recorded::single_target(effect) {
            receipts.iter().any(|receipt| manifest.contains(receipt, Some(target)))
        } else {
            receipts.iter().any(|receipt| manifest.contains(receipt, None))
        };
        if authorized { planned.suppression = PlanSuppressionPolicy::SenderOnly; }
        authorized
    });
}

/// Aggregate route receipts are assembled from per-resource progress, while
/// mutation receipts use exact matching. Both name existing frozen children.
pub(super) fn child_receipts(
    effect: &super::ExternalEffect,
    manifest: &super::FrozenRoomManifest,
) -> Vec<super::EffectReceiptKey> {
    let mut receipts = super::receipts::external_receipts(
        std::slice::from_ref(effect),
        manifest.recorded_intents(),
    )
    .ok()
    .and_then(|mut receipts| receipts.pop())
    .unwrap_or_default();
    for intent in manifest.recorded_intents() {
        if let Ok(Some(progress)) = super::RouteProgress::from_intent(intent, None, Vec::new()) {
            if progress.matches(effect) && !receipts.contains(&progress.receipt) {
                receipts.push(progress.receipt);
            }
        }
    }
    receipts
}
