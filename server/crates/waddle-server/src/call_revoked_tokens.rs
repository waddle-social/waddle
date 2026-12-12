//! Revoked provider credentials in the owning tenant's database.

use waddle_sfu::{Identity, JtiHash, ObservedCallSids, RevokedTokenBatch, RoomOccupancy, RoomSid};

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
        let now_ms = crate::time::now_ms();
        for token in tokens {
            // Match the whole-second expiry signed into the JWT.
            let expires_at_ms = token.expires_at.timestamp().saturating_mul(1000);
            if expires_at_ms > now_ms {
                tx.execute(
                    "INSERT INTO call_revoked_tokens (binding_id, identity, jti_hash, expires_at_ms) \
                     SELECT binding_id, ?, ?, ? FROM call_sfu_bindings \
                     WHERE binding_id = ? AND call_id = ? AND ended_at_ms IS NULL \
                     ON CONFLICT (binding_id, identity, jti_hash) DO NOTHING",
                    crate::db_params![
                        identity.as_str(),
                        token.jti_hash.as_str(),
                        expires_at_ms,
                        binding_id.as_str(),
                        call_id.as_str(),
                    ],
                )?;
            }
        }
        Ok(())
    })
    .await
}

pub(crate) async fn purge_expired(db: &Database, now_ms: i64) -> Result<(), DatabaseError> {
    db.write(move |tx| {
        tx.execute(
            "DELETE FROM call_revoked_tokens WHERE expires_at_ms <= ?",
            crate::db_params![now_ms],
        )?;
        Ok(())
    })
    .await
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

    let mut rows = tx.query(
        "SELECT 1 FROM call_revoked_tokens \
         WHERE binding_id = ? AND identity = ? AND jti_hash = ? AND expires_at_ms > ?",
        crate::db_params![
            binding.id.to_string(),
            identity.as_livekit_identity(),
            jti_hash.as_str(),
            now_ms,
        ],
    )?;
    let revoked = rows.next_row().is_some();
    drop(rows);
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
