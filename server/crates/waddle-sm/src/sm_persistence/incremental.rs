//! Bounded detached queue writes; no snapshot replacement on the append path.

use super::{
    DatabaseSmPersistence, KeyedSnapshotOutcome, PersistedDetachedAppend, SmPersistenceError,
};
use crate::sm_persistence::ingress_append::{self, NewDeliveryAuthorization};
use crate::writer::{write_settled, Settle};
use waddle_db::WriteTransaction;
use waddle_xmpp::stream_management::SmIngressAppendKey;

/// How the append ended: committed, or rolled back on an ingress ledger
/// conflict whose winner the caller reads once the transaction is gone.
enum Attempt {
    Outcome(KeyedSnapshotOutcome),
    LedgerConflict(SmIngressAppendKey),
}

pub(super) async fn append(
    storage: &DatabaseSmPersistence,
    append: PersistedDetachedAppend,
) -> Result<KeyedSnapshotOutcome, SmPersistenceError> {
    append.validate()?;
    let lock = storage.lock_for(&append.session.stream_id);
    let _guard = lock.lock().await;
    let attempt = write_settled(&storage.db, ingress_append::storage_error, move |tx| {
        append_in_write(tx, append)
    })
    .await?;
    match attempt {
        Attempt::Outcome(outcome) => Ok(outcome),
        Attempt::LedgerConflict(key) => {
            let winner = ingress_append::get(&storage.db, &key)
                .await?
                .ok_or_else(|| {
                    SmPersistenceError::Other(
                        "ingress append conflict winner missing after rollback".into(),
                    )
                })?;
            Ok(KeyedSnapshotOutcome::ObligationAlreadyAllocated {
                accepting_stream: winner.accepting_stream,
            })
        }
    }
}

fn append_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    append: PersistedDetachedAppend,
) -> Result<Settle<Attempt>, SmPersistenceError> {
    let stream_id = &append.session.stream_id;

    if append.new_delivery {
        let proof = append.ingress_append.as_ref().ok_or_else(|| {
            SmPersistenceError::Other("new delivery requires an ingress append".into())
        })?;
        if ingress_append::authorize_new_delivery_in_write(tx, &proof.key)?
            == NewDeliveryAuthorization::AlreadyResolved
        {
            return Ok(Settle::Rollback(Attempt::Outcome(
                KeyedSnapshotOutcome::ObligationAlreadyResolved,
            )));
        }
    }

    // Never upsert here: a deleted source must stay deleted, and the first
    // detach timestamp, principal, presence and expiry window stay untouched.
    // Materialize a decoded legacy NULL generation without replacing a concrete one.
    let updated = tx.execute(
            "UPDATE sm_sessions SET inbound_count = ?, outbound_count = ?, last_acked = ?, replay_gap_through = ?, occupancy_session = COALESCE(occupancy_session, ?) WHERE stream_id = ?",
            waddle_db::db_params![
                i64::from(append.session.inbound_count),
                i64::from(append.session.outbound_count),
                i64::from(append.session.last_acked),
                append.session.replay_gap_through.map(i64::from),
                append.session.occupancy_session.to_string(),
                stream_id.as_str().to_string(),
            ],
        ).map_err(|error| SmPersistenceError::Other(error.to_string()))?;
    if updated != 1 {
        return Err(SmPersistenceError::Other(
            "detached append source is missing".into(),
        ));
    }

    // Claim custody before inserting the replay row: a retry of the same
    // allocation must report the ledger winner, even at the same sequence.
    if let Some(proof) = &append.ingress_append {
        if let Err(error) = ingress_append::insert_in_write(tx, proof) {
            if !ingress_append::is_ledger_conflict(&error) {
                return Err(SmPersistenceError::Other(error.to_string()));
            }
            return Ok(Settle::Rollback(Attempt::LedgerConflict(proof.key.clone())));
        }
    }

    tx.execute(
            "INSERT INTO sm_unacked (stream_id, sequence, stanza_xml, original_receipt_at_ms, ingress_receipts, provenance) VALUES (?, ?, ?, ?, ?, ?)",
            waddle_db::db_params![
                stream_id.as_str().to_string(),
                i64::from(append.stanza.sequence),
                append.stanza.stanza.to_storage().into_owned(),
                append.stanza.original_receipt_at.timestamp_millis(),
                crate::sm_persistence::codec::encode_ingress_receipts(&append.stanza.ingress_receipts),
                append.stanza.provenance.encode(),
            ],
        ).map_err(|error| SmPersistenceError::Other(error.to_string()))?;
    // Explicit sequences are wrap-safe and bounded by this buffer push. The
    // newly inserted entry may itself have been immediately evicted.
    for sequence in &append.evicted_sequences {
        tx.execute(
            "DELETE FROM sm_unacked WHERE stream_id = ? AND sequence = ?",
            waddle_db::db_params![stream_id.as_str().to_string(), i64::from(*sequence)],
        )
        .map_err(|error| SmPersistenceError::Other(error.to_string()))?;
    }
    Ok(Settle::Commit(Attempt::Outcome(
        KeyedSnapshotOutcome::Committed,
    )))
}
