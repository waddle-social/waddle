//! Revoked provider credentials in the owning tenant's database.

use waddle_sfu::{
    CallBindingId, Identity, JtiHash, ObservedCallSids, RevokedTokenBatch, RoomOccupancy, RoomSid,
};

use crate::call_binding::CallBinding;
use crate::call_teardown_outbox::{CallTeardownOutboxError, CallTeardownOutboxStore};
use crate::db::{Database, DatabaseError, WriteTransaction};

pub(crate) async fn persist(db: &Database, batch: &RevokedTokenBatch) -> Result<(), DatabaseError> {
    let RevokedTokenBatch {
        call_id,
        binding_id,
        identity,
        tokens,
    } = batch.clone();
    let binding_id = binding_id.to_string();
    let identity = identity.as_livekit_identity();
    db.write(move |tx| {
        for token in tokens {
            tx.execute(
                "INSERT INTO call_revoked_tokens (binding_id, identity, jti_hash) \
                 SELECT binding_id, ?, ? FROM call_sfu_bindings \
                 WHERE binding_id = ? AND call_id = ? AND ended_at_ms IS NULL \
                 ON CONFLICT (binding_id, identity, jti_hash) DO NOTHING",
                crate::db_params![
                    identity.as_str(),
                    token.jti_hash.as_str(),
                    binding_id.as_str(),
                    call_id.as_str(),
                ],
            )?;
        }
        Ok(())
    })
    .await
}

pub(crate) async fn has_entries(
    db: &Database,
    binding_id: CallBindingId,
) -> Result<bool, DatabaseError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT 1 FROM call_revoked_tokens WHERE binding_id = ? LIMIT 1",
            crate::db_params![binding_id.to_string()],
        )
        .await?;
    Ok(rows.next().await?.is_some())
}

pub(crate) fn record_missing_sink(count: u64) {
    waddle_xmpp::counter_add!(
        "waddle.call.revocation.writer.missing",
        "1",
        "Revocation batches reported without a tenant writer.",
        count,
    );
}

pub(crate) fn enqueue_occupancy(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    room_sid: &RoomSid,
    occupancy: &RoomOccupancy,
    now_ms: i64,
) -> Result<(), CallTeardownOutboxError> {
    for participant in &occupancy.waddle {
        let Some(hash) = participant.jti_hash.as_ref() else {
            continue;
        };
        let evidence = ObservedCallSids {
            room_sid: Some(room_sid.clone()),
            participant_sid: participant.participant_sid.clone(),
            media_generation: participant.media_generation,
            binding_id: participant.binding_id,
            observed_event_at: None,
        };
        enqueue_observed(
            tx,
            binding,
            &participant.identity,
            &evidence,
            Some(hash),
            false,
            now_ms,
        )?;
    }
    Ok(())
}

pub(crate) fn enqueue_observed(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &ObservedCallSids,
    jti_hash: Option<&JtiHash>,
    pending_match: bool,
    now_ms: i64,
) -> Result<(), CallTeardownOutboxError> {
    let (Some(jti_hash), Some(room_sid), Some(participant_sid)) = (
        jti_hash,
        evidence.room_sid.as_ref(),
        evidence.participant_sid.as_ref(),
    ) else {
        return Ok(());
    };
    if evidence.binding_id != Some(binding.id)
        || binding.end.is_some()
        || binding.termination_requested_at_ms.is_some()
    {
        return Ok(());
    }

    let revoked = if pending_match {
        true
    } else {
        let mut rows = tx.query(
            "SELECT 1 FROM call_revoked_tokens \
             WHERE binding_id = ? AND identity = ? AND jti_hash = ?",
            crate::db_params![
                binding.id.to_string(),
                identity.as_livekit_identity(),
                jti_hash.as_str(),
            ],
        )?;
        rows.next_row().is_some()
    };
    if revoked {
        CallTeardownOutboxStore::append_observed_revocation(
            tx,
            binding,
            identity,
            room_sid,
            participant_sid,
            now_ms,
        )?;
    }
    Ok(())
}
