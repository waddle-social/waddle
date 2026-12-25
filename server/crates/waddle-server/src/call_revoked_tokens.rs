//! Revoked provider credentials in the owning tenant's database.

use jid::DomainPart;
use waddle_sfu::{
    CallBindingId, Identity, JtiHash, ObservedCallSids, RevokedTokenBatch, RoomOccupancy, RoomSid,
};

use crate::call_binding::{CallBinding, CallBindingStore};
use crate::call_teardown_outbox::{CallTeardownOutboxError, CallTeardownOutboxStore};
use crate::call_waiting_room::{admitted, refusal, AccountStanding, WaitingRoomRefusal};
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
            "SELECT 1 FROM call_revoked_tokens WHERE binding_id = ?1 \
             UNION ALL SELECT 1 FROM call_admission WHERE binding_id = ?1 AND decision IN ('removed','locked') LIMIT 1",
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

/// Queue the ejections an occupancy sample calls for. The caller has proved
/// that `room_sid` is the binding's live room.
pub(crate) fn enqueue_occupancy(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    room_sid: &RoomSid,
    occupancy: &RoomOccupancy,
    now_ms: i64,
) -> Result<(), CallTeardownOutboxError> {
    for participant in &occupancy.waddle {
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
            participant.jti_hash.as_ref(),
            participant.binding_id != Some(binding.id),
            now_ms,
        )?;
    }
    Ok(())
}

/// `known_revoked` is the caller's own proof against the credential: a local
/// revocation still being written, or a credential of another binding in the
/// binding's proven room. A participant belongs to the call its credential
/// was issued for.
pub(crate) fn enqueue_observed(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &ObservedCallSids,
    jti_hash: Option<&JtiHash>,
    known_revoked: bool,
    now_ms: i64,
) -> Result<(), CallTeardownOutboxError> {
    let (Some(credential_binding), Some(room_sid), Some(participant_sid)) = (
        evidence.binding_id,
        evidence.room_sid.as_ref(),
        evidence.participant_sid.as_ref(),
    ) else {
        return Ok(());
    };
    if binding.end.is_some() || binding.termination_requested_at_ms.is_some() {
        return Ok(());
    }

    // All credentials for a removed account are revoked for this binding,
    // including tokens issued on other replicas and older tokens without a JTI.
    // A locked call likewise refuses a credential issued before the lock
    // to an account that is not on its reconnect list.
    let revoked = if known_revoked {
        true
    } else if credential_binding != binding.id {
        false
    } else if CallBindingStore::removed(tx, binding.id, identity)?
        || CallBindingStore::locked_out(tx, binding.id, identity)?
    {
        true
    } else if let Some(jti_hash) = jti_hash {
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
    } else {
        false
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

/// A verified join report for this incarnation had no admitted identity.
pub(crate) fn enqueue_waiting_room_ejection(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    tenant: &DomainPart,
    identity: &Identity,
    evidence: &ObservedCallSids,
    standing: AccountStanding,
    now_ms: i64,
) -> Result<bool, CallTeardownOutboxError> {
    let (Some(room_sid), Some(participant_sid)) = (
        evidence.room_sid.as_ref(),
        evidence.participant_sid.as_ref(),
    ) else {
        return Ok(false);
    };
    if evidence.binding_id != Some(binding.id)
        || binding.end.is_some()
        || binding.termination_requested_at_ms.is_some()
    {
        return Ok(false);
    }
    let account = identity.as_jid().to_bare();
    let level = CallBindingStore::waiting_room(tx, binding, tenant)?;
    let Some(reason) = refusal(tx, level, Some(binding.id), &account, standing, true)? else {
        return Ok(false);
    };
    if reason == WaitingRoomRefusal::RoomNotOnRecord && admitted(tx, binding.id, &account)? {
        return Ok(false);
    }
    CallTeardownOutboxStore::append_observed_revocation(
        tx,
        binding,
        identity,
        room_sid,
        participant_sid,
        now_ms,
    )?;
    Ok(true)
}
