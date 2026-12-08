//! Atomic ordinary pending delivery and frozen notification settlement.
use crate::server::routes::interpret::effects::SettledRefusal;
use waddle_xmpp::ingress::{
    IngressEffectIntent, MessageKey, NotificationActivityMutation, NotificationCandidateOutcome,
    PendingDeliveryMutation,
};
use waddle_xmpp::pending_delivery::{InsertOutcome, PendingPayload, PendingRow, QuotaPolicy};

use crate::db::WriteTransaction;
use crate::ingress::decision::{EffectReceiptKey, IngressDecision};
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    run_with_retry, settle_recorded_in_write, CanonicalMessageRepository, EffectIntentRepository,
    EffectReceiptRepository, IngressUowError, IngressWrite, PendingReceiptRepository,
    RecoveryReceiptRepository, Settle,
};
use crate::notification_outbox::NotificationCandidateInsertOutcome;
use crate::server::routes::interpret::effects::delivery::{
    ExternalDeliveryEffect, PreparedOfflineNotification,
};
use crate::server::routes::interpret::effects::{EffectOutcome, SettledCompletion, SettledOutcome};
use crate::server::routes::interpret::Deps;

/// How long a settlement waits for the tenant's writer before it gives up and
/// never runs: the lock bound this effect's transaction was opened with.
const WRITER_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
enum StoreError {
    #[error(transparent)]
    Ingress(#[from] IngressUowError),
    #[error(transparent)]
    Pending(#[from] waddle_xmpp::pending_delivery::storage::PendingStorageError),
}

enum StoreOutcome {
    Settled(SettledOutcome),
    QuotaExceeded(SettledOutcome),
}

#[cfg(test)]
static FAIL_BEFORE_SETTLEMENT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<waddle_xmpp::ingress::MessageKey, IngressUowError>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn fail_before_offline_settlement(key: waddle_xmpp::ingress::MessageKey) {
    FAIL_BEFORE_SETTLEMENT
        .lock()
        .expect("offline fault hooks")
        .insert(key, IngressUowError::Timeout);
}

#[cfg(test)]
pub(crate) fn retry_before_offline_settlement(
    key: waddle_xmpp::ingress::MessageKey,
    retry_class: crate::ingress_uow::DbRetryClass,
) {
    FAIL_BEFORE_SETTLEMENT
        .lock()
        .expect("offline fault hooks")
        .insert(
            key,
            IngressUowError::Database {
                retry_class,
                cause: None,
            },
        );
}

pub(super) async fn execute(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalDeliveryEffect,
    deps: &Deps<'_>,
) -> EffectOutcome {
    let ExternalDeliveryEffect::QueueOfflineDelivery {
        row,
        prepared_notification,
        original_message,
    } = effect
    else {
        return EffectOutcome::Unavailable;
    };
    let Some(storage) = deps.pending_of(&row.recipient) else {
        return EffectOutcome::Unavailable;
    };
    // Each failed store drops its transaction before the next attempt. Only
    // typed ingress database classes are retryable; pending-storage errors
    // remain unchanged. The executor's deadline encloses this entire future.
    let result = run_with_retry(5, || async {
        match store(
            uow,
            decision,
            index,
            row,
            prepared_notification,
            storage.quota_policy(),
        )
        .await
        {
            Err(StoreError::Ingress(error)) => Err(error),
            result => Ok(result),
        }
    })
    .await
    .map_err(|failure| StoreError::Ingress(failure.last_error))
    .and_then(std::convert::identity);
    match result {
        Ok(StoreOutcome::Settled(settled)) => EffectOutcome::Settled(settled),
        Ok(StoreOutcome::QuotaExceeded(mut settled)) => {
            settled.refusal = Some(SettledRefusal::OfflineQuotaExceeded);
            // The host consumes the typed refusal; its synthetic sender can
            // share a full JID with an unrelated registered client.
            if deps.host_sender.is_none() {
                crate::server::routes::interpret::offline_delivery::bounce_offline_quota(
                    deps,
                    &row.recipient,
                    original_message,
                )
                .await;
            }
            EffectOutcome::Settled(settled)
        }
        Err(error) => {
            tracing::warn!(%error, "offline delivery settlement failed");
            EffectOutcome::Settled(SettledOutcome {
                refusal: None,
                persisted: Vec::new(),
                completion: SettledCompletion::Uncertain,
                detached: None,
            })
        }
    }
}

/// The frozen inputs of one settlement, owned so the writer closure can
/// carry them.
struct Frozen {
    key: MessageKey,
    row: PendingRow,
    prepared: PreparedOfflineNotification,
    receipts: Vec<EffectReceiptKey>,
    quota: QuotaPolicy,
}

async fn store(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    row: &PendingRow,
    prepared: &PreparedOfflineNotification,
    quota: QuotaPolicy,
) -> Result<StoreOutcome, StoreError> {
    let frozen = Frozen {
        key: decision
            .message_key
            .ok_or(IngressUowError::EffectIntentMessageMissing)?,
        row: row.clone(),
        prepared: prepared.clone(),
        receipts: decision.external_receipts[index].clone(),
        quota,
    };
    // One write transaction with no await while the writer is held. Any
    // refusal rolls the pending row and its candidate back, and a candidate
    // is handed to the outbox only after the commit.
    uow.write_command(WRITER_ACQUISITION, move |write| {
        Ok(match settle_in_write(write, &frozen) {
            Ok(outcome) => Settle::Commit(Ok(outcome)),
            Err(StoreError::Pending(error)) => Settle::Rollback(Err(error)),
            Err(StoreError::Ingress(error)) => return Err(error),
        })
    })
    .await?
    .map_err(StoreError::Pending)
}

fn settle_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    frozen: &Frozen,
) -> Result<StoreOutcome, StoreError> {
    let Frozen {
        key,
        row,
        receipts,
        quota,
        ..
    } = frozen;
    let key = *key;
    if !CanonicalMessageRepository::lock_in_write(write.transaction_mut(), key)? {
        return Err(IngressUowError::EffectIntentMessageMissing.into());
    }
    let pending = pending_intent(row);
    let receipt = crate::ingress::receipt_key(&pending)?;
    let already_receipted = EffectReceiptRepository::contains_in_write(
        write.transaction_mut(),
        key,
        receipt.kind,
        &receipt.semantic_identity_hash,
    )?;
    if already_receipted && owned_receipts_complete(write.transaction_mut(), key, receipts)? {
        // A settled refusal has no pending row or candidate to recreate.
        return Ok(StoreOutcome::Settled(complete(Vec::new())));
    }
    if !already_receipted
        && !PendingReceiptRepository::contains_in_write(write.transaction_mut(), &row.id)?
    {
        match PendingReceiptRepository::insert_in_write(write.transaction_mut(), row, *quota)? {
            InsertOutcome::Inserted => {}
            refused @ (InsertOutcome::QuotaExceeded | InsertOutcome::RecipientRetired) => {
                return Ok(settle_refusal(
                    write.transaction_mut(),
                    key,
                    receipts,
                    refused,
                )?);
            }
        }
    }
    let mut evidence = if already_receipted {
        Vec::new()
    } else {
        vec![pending.clone()]
    };
    notification_evidence(write, key, frozen, &mut evidence)?;
    #[cfg(test)]
    if let Some(error) = FAIL_BEFORE_SETTLEMENT
        .lock()
        .expect("offline fault hooks")
        .remove(&key)
    {
        return Err(error.into());
    }
    let persisted = settle_recorded_in_write(write.transaction_mut(), key, &evidence)?;
    if !already_receipted && !persisted.contains(&pending) {
        return Err(IngressUowError::EffectIntentConflict.into());
    }
    let complete = owned_receipts_complete(write.transaction_mut(), key, receipts)?;
    Ok(StoreOutcome::Settled(SettledOutcome {
        completion: if complete {
            SettledCompletion::Complete
        } else {
            SettledCompletion::Incomplete
        },
        ..self::complete(persisted)
    }))
}

fn complete(persisted: Vec<IngressEffectIntent>) -> SettledOutcome {
    SettledOutcome {
        refusal: None,
        persisted,
        completion: SettledCompletion::Complete,
        detached: None,
    }
}

/// Refusal resolves the pending delivery and its notification previews.
/// The caller commits before the keyless sender bounce: a crash between
/// commit and bounce loses the bounce (at-most-once), the RFC's trade for
/// keyless sinks. Bouncing first would repeat the refusal on every retry.
///
/// A retired recipient's message is discarded unanswered (RFC 6121 §8.5.1
/// lets a server ignore a message to an account that does not exist); only a
/// full store bounces.
fn settle_refusal(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    receipts: &[EffectReceiptKey],
    refused: InsertOutcome,
) -> Result<StoreOutcome, IngressUowError> {
    let mut evidence = Vec::new();
    for intent in EffectIntentRepository::load_in_write(tx, key)? {
        if receipts.contains(&crate::ingress::receipt_key(&intent)?) {
            evidence.push(intent);
        }
    }
    let settled = complete(settle_recorded_in_write(tx, key, &evidence)?);
    Ok(if refused == InsertOutcome::QuotaExceeded {
        StoreOutcome::QuotaExceeded(settled)
    } else {
        StoreOutcome::Settled(settled)
    })
}

fn owned_receipts_complete(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    receipts: &[EffectReceiptKey],
) -> Result<bool, IngressUowError> {
    for receipt in receipts {
        if !EffectReceiptRepository::contains_in_write(
            tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn pending_intent(row: &PendingRow) -> IngressEffectIntent {
    IngressEffectIntent::PendingDelivery {
        mutation: match &row.payload {
            PendingPayload::Archived(archive_stanza_id) => PendingDeliveryMutation::Archived {
                recipient: row.recipient.clone(),
                row_id: row.id.clone(),
                archive_stanza_id: archive_stanza_id.clone(),
            },
            PendingPayload::Transient(_) => PendingDeliveryMutation::Transient {
                recipient: row.recipient.clone(),
                row_id: row.id.clone(),
            },
        },
    }
}

fn notification_evidence(
    write: &mut IngressWrite<'_, '_, '_>,
    key: MessageKey,
    frozen: &Frozen,
    evidence: &mut Vec<IngressEffectIntent>,
) -> Result<(), StoreError> {
    let Frozen {
        row,
        prepared,
        receipts,
        ..
    } = frozen;
    let PendingPayload::Archived(archive_stanza_id) = &row.payload else {
        return Ok(());
    };
    match prepared {
        PreparedOfflineNotification::Prepared(candidate) => {
            if candidate.recipient_bare_jid() != &row.recipient
                || candidate.archive_stanza_id() != archive_stanza_id
            {
                return Err(IngressUowError::EffectIntentConflict.into());
            }
            let outcome = match RecoveryReceiptRepository::insert_candidate_in_write(
                write,
                key,
                candidate,
                row.original_receipt_at.timestamp_millis(),
            )? {
                NotificationCandidateInsertOutcome::Inserted => {
                    NotificationCandidateOutcome::Inserted
                }
                NotificationCandidateInsertOutcome::Duplicate => {
                    NotificationCandidateOutcome::Duplicate
                }
            };
            evidence.push(IngressEffectIntent::NotificationActivityPreview {
                owner: row.recipient.clone(),
                mutation: NotificationActivityMutation::NotificationCandidate {
                    conversation: row.recipient.clone(),
                    archive_stanza_id: archive_stanza_id.clone(),
                    outcome,
                },
            });
        }
        PreparedOfflineNotification::Suppressed => {}
        PreparedOfflineNotification::RetryLater => return Ok(()),
    }
    let marker = IngressEffectIntent::NotificationActivityPreview {
        owner: row.recipient.clone(),
        mutation: NotificationActivityMutation::OfflineDelivery {
            conversation: row.recipient.clone(),
            archive_stanza_id: archive_stanza_id.clone(),
        },
    };
    if receipts.contains(&crate::ingress::receipt_key(&marker)?) {
        PendingReceiptRepository::mark_notification_outboxed_in_write(
            write.transaction_mut(),
            &row.id,
        )?;
        evidence.push(marker);
    }
    Ok(())
}
