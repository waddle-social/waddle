//! Commit notification work and its recorded obligations under one canonical lock.
use crate::ingress::decision::IngressDecision;
use crate::ingress::EffectReceiptKey;
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    settle_recorded_in_write, CanonicalMessageRepository, EffectReceiptRepository, IngressUowError,
    IngressWrite, RecoveryCompletion, RecoveryReceiptRepository, Settle,
};
use crate::notification_outbox::NotificationCandidateInsertOutcome;
use crate::server::routes::interpret::effects::room::ExternalRoomEffect;
use crate::server::routes::interpret::effects::{EffectOutcome, SettledCompletion, SettledOutcome};
use std::time::Duration;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::ingress::{
    GroupchatNotificationRecoveryAction, GroupchatNotificationRecoveryMutation,
    IngressEffectIntent, NotificationActivityMutation, NotificationCandidateOutcome,
};

#[cfg(test)]
static FAIL_AFTER_UPDATE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<waddle_xmpp::ingress::MessageKey>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
pub(crate) fn fail_after_recovery_update(key: waddle_xmpp::ingress::MessageKey) {
    FAIL_AFTER_UPDATE
        .lock()
        .expect("recovery fault hooks")
        .insert(key);
}

pub(super) async fn execute(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalRoomEffect,
) -> EffectOutcome {
    match store(uow, decision, index, effect).await {
        Ok(outcome) => EffectOutcome::Settled(outcome),
        Err(error) => {
            tracing::warn!(%error, "notification recovery settlement failed");
            EffectOutcome::Unavailable
        }
    }
}

async fn store(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalRoomEffect,
) -> Result<SettledOutcome, IngressUowError> {
    if !matches!(effect, ExternalRoomEffect::NotificationCandidate { .. }) {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    let key = decision
        .message_key
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let effect = effect.clone();
    let receipts = decision.external_receipts[index].clone();
    uow.write_command(Duration::from_millis(100), move |write| {
        store_in_write(write, key, &effect, &receipts).map(Settle::Commit)
    })
    .await
}

fn store_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    key: MessageKey,
    effect: &ExternalRoomEffect,
    receipts: &[EffectReceiptKey],
) -> Result<SettledOutcome, IngressUowError> {
    let ExternalRoomEffect::NotificationCandidate {
        owner,
        room,
        archive_stanza_id,
        candidate,
        recovery,
    } = effect
    else {
        return Err(IngressUowError::EffectIntentMessageMissing);
    };
    if !CanonicalMessageRepository::lock_in_write(write.transaction_mut(), key)? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    let mut evidence = Vec::new();
    if let Some(candidate) = candidate {
        if candidate.recipient_bare_jid() != owner
            || candidate.conversation_jid() != room
            || candidate.archive_stanza_id() != archive_stanza_id
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let created_at_ms = recovery
            .as_ref()
            .map_or_else(crate::time::now_ms, |recovery| recovery.created_at_ms);
        let outcome = match RecoveryReceiptRepository::insert_candidate_in_write(
            write,
            key,
            candidate,
            created_at_ms,
        )? {
            NotificationCandidateInsertOutcome::Inserted => NotificationCandidateOutcome::Inserted,
            NotificationCandidateInsertOutcome::Duplicate => {
                NotificationCandidateOutcome::Duplicate
            }
        };
        evidence.push(IngressEffectIntent::NotificationActivityPreview {
            owner: owner.clone(),
            mutation: NotificationActivityMutation::NotificationCandidate {
                conversation: room.clone(),
                archive_stanza_id: archive_stanza_id.clone(),
                outcome,
            },
        });
    }
    let tx = write.transaction_mut();
    if let Some(recovery) = recovery {
        if &recovery.key.recipient != owner
            || &recovery.key.room != room
            || &recovery.key.archive_stanza_id != archive_stanza_id
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        match RecoveryReceiptRepository::complete_in_write(tx, key, &recovery.key)? {
            RecoveryCompletion::Missing => return Err(IngressUowError::EffectIntentMessageMissing),
            RecoveryCompletion::Completed | RecoveryCompletion::AlreadyCompleted => {}
        }
        #[cfg(test)]
        if FAIL_AFTER_UPDATE
            .lock()
            .expect("recovery fault hooks")
            .remove(&key)
        {
            return Err(IngressUowError::Timeout);
        }
        evidence.push(IngressEffectIntent::GroupchatNotificationRecovery {
            mutation: GroupchatNotificationRecoveryMutation {
                recipient: recovery.key.recipient.clone(),
                room: recovery.key.room.clone(),
                thread_id: recovery
                    .key
                    .thread_id
                    .clone()
                    .map(|thread| {
                        waddle_xmpp_core::mam::ThreadId::try_new(thread)
                            .ok_or(IngressUowError::EffectIntentConflict)
                    })
                    .transpose()?,
                archive_stanza_id: recovery.key.archive_stanza_id.clone(),
                sender: recovery.sender_jid.clone(),
                is_live_occupant: recovery.is_live_occupant,
                room_members_only: recovery.room_members_only,
                sender_can_broadcast_channel_mention: recovery.sender_can_broadcast_channel_mention,
                created_at_ms: recovery.created_at_ms,
                action: GroupchatNotificationRecoveryAction::Completed,
            },
        });
    }
    let persisted = settle_recorded_in_write(tx, key, &evidence)?;
    let mut complete = true;
    for receipt in receipts {
        if !EffectReceiptRepository::contains_in_write(
            tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )? {
            complete = false;
        }
    }
    Ok(SettledOutcome {
        refusal: None,
        persisted,
        completion: if complete {
            SettledCompletion::Complete
        } else {
            SettledCompletion::Incomplete
        },
        detached: None,
    })
}
