use super::identity::IngressStreamIdentity;
use crate::db::WriteTransaction;
use crate::ingress_substrate::{FrontierOutcome, MessageWriteOutcome};
use crate::ingress_uow::{
    IngressUowError, IngressUowTransaction, SmIngressRepository, SmIngressStreamRepository,
};
use waddle_xmpp::ingress::{IngressOrdinal, MessageKey, SmIngressId, WireHandledCount};
use waddle_xmpp::pending_delivery::SmSessionId;

#[derive(Debug)]
pub(crate) struct StreamAttempt {
    pub id: SmIngressId,
    pub ordinal: IngressOrdinal,
    pub bound: Option<(MessageKey, IngressOrdinal)>,
    wire: WireHandledCount,
    checkpoint: WireHandledCount,
}
/// The stream a resumable identity names, and the positions it reserved.
struct StreamParts<'a> {
    stream_id: &'a SmSessionId,
    sm_ingress_id: SmIngressId,
    reserved_wire_position: WireHandledCount,
    checkpoint_h: WireHandledCount,
}

fn stream_parts(identity: &IngressStreamIdentity) -> Option<StreamParts<'_>> {
    match identity {
        IngressStreamIdentity::Resumable {
            stream_id,
            sm_ingress_id,
            reserved_wire_position,
            checkpoint_h,
            ..
        } => Some(StreamParts {
            stream_id,
            sm_ingress_id: *sm_ingress_id,
            reserved_wire_position: *reserved_wire_position,
            checkpoint_h: *checkpoint_h,
        }),
        IngressStreamIdentity::Ephemeral { .. }
        | IngressStreamIdentity::Relayed { .. }
        | IngressStreamIdentity::Extension { .. }
        | IngressStreamIdentity::RoomResult { .. }
        | IngressStreamIdentity::Remote { .. } => None,
    }
}

/// The stored stream must be the one admission reserved.
fn stored_identity_matches(id: SmIngressId, reserved: SmIngressId) -> Result<(), IngressUowError> {
    if id == reserved {
        Ok(())
    } else {
        Err(IngressUowError::InvalidStoredSmIngressId)
    }
}

/// The ordinal of this attempt: the one a replay of the wire position is
/// already bound to, else the next after the frontier.
fn attempt_for(
    parts: &StreamParts<'_>,
    id: SmIngressId,
    handled: u64,
    bound: Option<(MessageKey, IngressOrdinal)>,
) -> Result<StreamAttempt, IngressUowError> {
    let ordinal = match bound {
        Some((_, ordinal)) => ordinal,
        None => IngressOrdinal::from_storage(
            handled
                .checked_add(1)
                .ok_or(IngressUowError::InvalidStoredFrontier)?,
        )
        .map_err(|_| IngressUowError::InvalidStoredFrontier)?,
    };
    Ok(StreamAttempt {
        id,
        ordinal,
        bound,
        wire: parts.reserved_wire_position,
        checkpoint: parts.checkpoint_h,
    })
}

pub(crate) async fn lock_stream(
    tx: &mut IngressUowTransaction<'_>,
    identity: &IngressStreamIdentity,
) -> Result<Option<StreamAttempt>, IngressUowError> {
    let Some(parts) = stream_parts(identity) else {
        return Ok(None);
    };
    let locked = SmIngressStreamRepository::lock_single_node(tx, parts.stream_id).await?;
    let (id, handled) = match locked {
        Some(locked) => locked,
        None => {
            SmIngressStreamRepository::mint_reserved(tx, parts.stream_id, parts.sm_ingress_id)
                .await?;
            (parts.sm_ingress_id, 0)
        }
    };
    stored_identity_matches(id, parts.sm_ingress_id)?;
    let bound =
        SmIngressRepository::lookup_wire_binding(tx, id, parts.reserved_wire_position).await?;
    attempt_for(&parts, id, handled, bound).map(Some)
}

/// [`lock_stream`] inside a synchronous write closure: the same reads and
/// writes in the same order and the same attempt. Called only by the
/// equivalence suite until the commit transaction runs as one closure.
#[cfg(feature = "test-support")]
pub(crate) fn lock_stream_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    identity: &IngressStreamIdentity,
) -> Result<Option<StreamAttempt>, IngressUowError> {
    let Some(parts) = stream_parts(identity) else {
        return Ok(None);
    };
    let locked = SmIngressStreamRepository::lock_single_node_in_write(tx, parts.stream_id)?;
    let (id, handled) = match locked {
        Some(locked) => locked,
        None => {
            SmIngressStreamRepository::mint_reserved_in_write(
                tx,
                parts.stream_id,
                parts.sm_ingress_id,
            )?;
            (parts.sm_ingress_id, 0)
        }
    };
    stored_identity_matches(id, parts.sm_ingress_id)?;
    let bound =
        SmIngressRepository::lookup_wire_binding_in_write(tx, id, parts.reserved_wire_position)?;
    attempt_for(&parts, id, handled, bound).map(Some)
}

/// A reference to a message that vanished cannot be recorded.
fn reference_recorded(outcome: MessageWriteOutcome) -> Result<(), IngressUowError> {
    if matches!(outcome, MessageWriteOutcome::MessageVanished) {
        Err(IngressUowError::EffectIntentMessageMissing)
    } else {
        Ok(())
    }
}

/// A frontier another transaction moved past this ordinal is stale.
fn frontier_advanced(outcome: FrontierOutcome) -> Result<(), IngressUowError> {
    if matches!(outcome, FrontierOutcome::Stale { .. }) {
        Err(IngressUowError::IngressFrontierStale)
    } else {
        Ok(())
    }
}

pub(crate) async fn finish_stream(
    tx: &mut IngressUowTransaction<'_>,
    stream: Option<&StreamAttempt>,
    key: MessageKey,
) -> Result<(), IngressUowError> {
    let Some(stream) = stream else {
        return Ok(());
    };
    let checkpoint = stream.checkpoint;
    reference_recorded(
        SmIngressRepository::insert_sm_ref(tx, stream.id, stream.ordinal, stream.wire, key).await?,
    )?;
    if stream.bound.is_some() {
        SmIngressStreamRepository::flush_checkpoint(tx, stream.id, checkpoint).await?;
        Ok(())
    } else {
        frontier_advanced(
            SmIngressStreamRepository::advance_frontier(tx, stream.id, stream.ordinal, checkpoint)
                .await?,
        )
    }
}

/// [`finish_stream`] inside a synchronous write closure. Called only by the
/// equivalence suite until the commit transaction runs as one closure.
#[cfg(feature = "test-support")]
pub(crate) fn finish_stream_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream: Option<&StreamAttempt>,
    key: MessageKey,
) -> Result<(), IngressUowError> {
    let Some(stream) = stream else {
        return Ok(());
    };
    let checkpoint = stream.checkpoint;
    reference_recorded(SmIngressRepository::insert_sm_ref_in_write(
        tx,
        stream.id,
        stream.ordinal,
        stream.wire,
        key,
    )?)?;
    if stream.bound.is_some() {
        SmIngressStreamRepository::flush_checkpoint_in_write(tx, stream.id, checkpoint)?;
        Ok(())
    } else {
        frontier_advanced(SmIngressStreamRepository::advance_frontier_in_write(
            tx,
            stream.id,
            stream.ordinal,
            checkpoint,
        )?)
    }
}
