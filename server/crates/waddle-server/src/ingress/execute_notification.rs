//! Commit a frozen live-recipient call candidate and its receipt atomically.
use crate::ingress::decision::{EffectReceiptKey, IngressDecision};
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    run_with_retry, settle_recorded_in_write, CanonicalMessageRepository, EffectReceiptRepository,
    IngressUowError, IngressWrite, RecoveryReceiptRepository, Settle,
};
use crate::notification_outbox::{NotificationCandidate, NotificationCandidateInsertOutcome};
use crate::server::routes::interpret::effects::delivery::ExternalDeliveryEffect;
use crate::server::routes::interpret::effects::{EffectOutcome, SettledCompletion, SettledOutcome};
use waddle_xmpp::ingress::{
    IngressEffectIntent, MessageKey, NotificationActivityMutation, NotificationCandidateOutcome,
};

/// How long a command waits for the tenant's writer before it gives up and
/// never runs: the lock bound this effect's transaction was opened with.
const WRITER_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

#[cfg(test)]
tokio::task_local! {
    static LOSE_COMMIT_ACK: bool;
}

pub(super) async fn execute(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalDeliveryEffect,
) -> EffectOutcome {
    match run_with_retry(5, || store(uow, decision, index, effect)).await {
        Ok(outcome) => EffectOutcome::Settled(outcome),
        Err(failure) => {
            tracing::warn!(error = %failure.last_error, "live call notification settlement failed");
            EffectOutcome::Settled(SettledOutcome {
                refusal: None,
                persisted: Vec::new(),
                completion: SettledCompletion::Uncertain,
                detached: None,
            })
        }
    }
}

async fn store(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalDeliveryEffect,
) -> Result<SettledOutcome, IngressUowError> {
    let ExternalDeliveryEffect::NotificationCandidate { candidate } = effect else {
        return Err(IngressUowError::EffectIntentConflict);
    };
    let key = decision
        .message_key
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let candidate = candidate.clone();
    let expected = decision.external_receipts.get(index).cloned();
    // One write transaction with no await while the writer is held. Any error
    // rolls the candidate back with its custody, and a candidate is handed to
    // the outbox only after the commit.
    let outcome = uow
        .write_command(WRITER_ACQUISITION, move |write| {
            let outcome = settle_in_write(write, key, &candidate, expected.as_deref())?;
            Ok(Settle::Commit(outcome))
        })
        .await?;
    // Model a successful commit whose acknowledgement never reaches the arm.
    #[cfg(test)]
    if LOSE_COMMIT_ACK.try_with(|lose| *lose).unwrap_or(false) {
        return Err(IngressUowError::Timeout);
    }
    Ok(outcome)
}

/// Record the candidate unless its effect already settled, then settle it.
fn settle_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    key: MessageKey,
    candidate: &NotificationCandidate,
    expected: Option<&[EffectReceiptKey]>,
) -> Result<SettledOutcome, IngressUowError> {
    if !CanonicalMessageRepository::lock_in_write(write.transaction_mut(), key)? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    let intent = candidate_intent(candidate, NotificationCandidateOutcome::Inserted);
    let receipt = crate::ingress::receipt_key(&intent)?;
    if expected != Some(std::slice::from_ref(&receipt)) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    // Replaying a settled effect must not recreate a candidate already drained
    // from the outbox, or one maintenance deliberately expired.
    if has_receipt_in_write(write, key, &receipt)? {
        return Ok(complete(Vec::new()));
    }
    let created_at = CanonicalMessageRepository::created_at_in_write(write.transaction_mut(), key)?;
    let outcome = match RecoveryReceiptRepository::insert_candidate_in_write(
        write,
        key,
        candidate,
        created_at.timestamp_millis(),
    )? {
        NotificationCandidateInsertOutcome::Inserted => NotificationCandidateOutcome::Inserted,
        NotificationCandidateInsertOutcome::Duplicate => NotificationCandidateOutcome::Duplicate,
    };
    let evidence = candidate_intent(candidate, outcome);
    let persisted = settle_recorded_in_write(write.transaction_mut(), key, &[evidence])?;
    if !has_receipt_in_write(write, key, &receipt)? {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(complete(persisted))
}

/// The activity preview that records `outcome` for the candidate's recipient.
/// DM receipts follow the offline path's recipient-owned shape.
fn candidate_intent(
    candidate: &NotificationCandidate,
    outcome: NotificationCandidateOutcome,
) -> IngressEffectIntent {
    IngressEffectIntent::NotificationActivityPreview {
        owner: candidate.recipient_bare_jid().clone(),
        mutation: NotificationActivityMutation::NotificationCandidate {
            conversation: candidate.recipient_bare_jid().clone(),
            archive_stanza_id: candidate.archive_stanza_id().clone(),
            outcome,
        },
    }
}

fn has_receipt_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    key: MessageKey,
    receipt: &EffectReceiptKey,
) -> Result<bool, IngressUowError> {
    EffectReceiptRepository::contains_in_write(
        write.transaction_mut(),
        key,
        receipt.kind,
        &receipt.semantic_identity_hash,
    )
}

fn complete(persisted: Vec<IngressEffectIntent>) -> SettledOutcome {
    SettledOutcome {
        refusal: None,
        persisted,
        completion: SettledCompletion::Complete,
        detached: None,
    }
}

#[cfg(test)]
#[path = "execute_notification_tests.rs"]
mod tests;
