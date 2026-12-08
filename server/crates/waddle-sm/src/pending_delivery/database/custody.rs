//! Transfer independent ingress custody into pending delivery in one transaction.

use super::implementation::{
    assert_claim_in_write, identity_guard_owns, insert_with_ledger_in_write,
};
use super::retired::RetiredLedger;
use super::{
    claim_error_to_pending_storage_error, DatabasePendingDeliveryStorage, Entity, EntityType,
    InsertOutcome, PendingRow, PendingStorageError, QuotaPolicy, SmClaimFence,
};
use crate::writer::write_committed;
use waddle_db::{DatabaseError, Value, WriteTransaction};
use waddle_xmpp::pending_delivery::storage::CustodyInsertOutcome;
use waddle_xmpp::stream_management::persistence::PersistedIngressAppend;

fn storage_error(error: DatabaseError) -> PendingStorageError {
    PendingStorageError::Other(error.to_string())
}

pub(super) async fn insert(
    storage: &DatabasePendingDeliveryStorage,
    row: PendingRow,
    append: &PersistedIngressAppend,
) -> Result<CustodyInsertOutcome, PendingStorageError> {
    if row.recipient != append.key.resource.to_bare()
        || row.original_receipt_at != append.original_receipt_at
    {
        return Err(PendingStorageError::Other(
            "pending row does not match ingress custody recipient and receipt time".to_owned(),
        ));
    }
    let (quota, ledger, append_owned) = (
        storage.quota,
        storage.retired_ledger.clone(),
        append.clone(),
    );
    let Some(fencing) = &storage.fencing else {
        return write_committed(&storage.db, storage_error, move |tx| {
            transfer_in_write(tx, &row, &append_owned, quota, &ledger)
        })
        .await;
    };

    let entity = Entity::new(
        EntityType::SmSession,
        append.accepting_stream.as_str().to_owned(),
    );
    let identity = fencing.node_identity.current();
    let epoch = fencing
        .claim_store
        .ensure_claimed(&entity, &identity)
        .await
        .map_err(|error| claim_error_to_pending_storage_error(error, entity.clone()))?;
    let claim_fence = SmClaimFence::new(identity, epoch);
    let Some(identity_guard) = fencing
        .node_identity
        .guard_if_current(claim_fence.owner())
        .await
    else {
        return Err(PendingStorageError::NotOwner { entity });
    };
    if !identity_guard_owns(&fencing.node_identity, &identity_guard, &claim_fence) {
        return Err(PendingStorageError::NotOwner { entity });
    }
    let outcome = write_committed(&storage.db, storage_error, move |tx| {
        // All transfer paths lock in this order: claim, custody, recipient quota.
        assert_claim_in_write(tx, &entity, &claim_fence)?;
        transfer_in_write(tx, &row, &append_owned, quota, &ledger)
    })
    .await;
    // Held through the commit, as the transaction asserted it.
    drop(identity_guard);
    outcome
}

/// `append`'s allocation as the statements bind it.
fn allocation_params(append: &PersistedIngressAppend) -> Vec<Value> {
    waddle_db::db_params![
        append.key.message_key.to_storage().to_string(),
        i64::from(append.key.kind.to_storage()),
        append.key.semantic_identity_hash.to_vec(),
        append.key.resource.to_string(),
        append.accepting_stream.as_str().to_string(),
        i64::from(append.sequence)
    ]
}

const ALLOCATION_KEY: &str = "message_key = ? AND receipt_kind = ? AND semantic_identity_hash = ? AND resource = ? AND accepting_stream_id = ? AND sequence = ?";

fn transfer_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    row: &PendingRow,
    append: &PersistedIngressAppend,
    quota: QuotaPolicy,
    ledger: &RetiredLedger,
) -> Result<CustodyInsertOutcome, PendingStorageError> {
    // The no-op UPDATE takes an exclusive row lock on both SQL backends.
    // A concurrent tombstone must either win before this lock (no insert),
    // or wait for the pending row and then scrub it after this commit.
    let held = tx
        .execute(
            &format!(
                "UPDATE sm_ingress_appends SET disposition = disposition WHERE {ALLOCATION_KEY}"
            ),
            allocation_params(append),
        )
        .map_err(storage_error)?;
    if held != 1 {
        return Err(PendingStorageError::Other(
            "exact ingress custody allocation is absent from pending storage database".to_owned(),
        ));
    }
    let current = tx
        .query_one(
            &format!("SELECT disposition FROM sm_ingress_appends WHERE {ALLOCATION_KEY}"),
            allocation_params(append),
        )
        .map_err(storage_error)?
        .ok_or_else(|| {
            PendingStorageError::Other("locked ingress custody allocation disappeared".to_owned())
        })?;
    match current.get::<i64>(0).map_err(storage_error)? {
        0 => {}
        1..=3 => return Ok(CustodyInsertOutcome::AlreadyCompleted),
        _ => {
            return Err(PendingStorageError::Other(
                "invalid ingress custody disposition".to_owned(),
            ))
        }
    }
    let (disposition, outcome) = match insert_with_ledger_in_write(tx, row, quota, ledger)? {
        InsertOutcome::QuotaExceeded => return Ok(CustodyInsertOutcome::QuotaExceeded),
        // Promoted: the payload is in the recipient's offline store.
        InsertOutcome::Inserted => (2_i64, CustodyInsertOutcome::Inserted),
        // The recipient's account was retired and its store keeps nothing:
        // the custody ends without delivery, as a retraction's scrub ends
        // it (Tombstoned), so that no later recovery hands the payload on.
        InsertOutcome::RecipientRetired => (3_i64, CustodyInsertOutcome::RecipientRetired),
    };
    let mut params = vec![Value::from(disposition)];
    params.extend(allocation_params(append));
    let completed = tx
        .execute(
            &format!("UPDATE sm_ingress_appends SET disposition = ? WHERE {ALLOCATION_KEY} AND disposition = 0"),
            params,
        )
        .map_err(storage_error)?;
    if completed != 1 {
        return Err(PendingStorageError::Other(
            "locked ingress custody transition failed".to_owned(),
        ));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
