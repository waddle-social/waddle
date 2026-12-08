//! Reconcile notification obligations without exposing ingress transactions.
use super::IngressAuthority;
use crate::db::WriteTransaction;
use crate::ingress_substrate::MessageEnvelope;
use crate::ingress_uow::{
    settle_recorded_in_write, CanonicalMessageRepository, EffectIntentRepository,
    EffectReceiptRepository, IngressUowError, IngressWrite, PendingNotificationPreparation,
    PendingNotificationRecovery, RecoveryCompletion, RecoveryReceiptRepository, Settle,
};
use crate::notification_outbox::{NotificationCandidate, NotificationCandidateInsertOutcome};
use crate::server::routes::interpret::DeliveryExecutionContext;
use waddle_xmpp::inbox::storage::GroupchatNotificationRecovery;
use waddle_xmpp::ingress::{
    GroupchatNotificationRecoveryAction, IngressEffectIntent, NotificationActivityMutation,
    NotificationCandidateOutcome,
};
use waddle_xmpp::xep::xep0424::is_retraction_message;

/// Frozen work read under the canonical lock. Policy evaluation happens only after release.
#[derive(Debug)]
pub enum RecoveryPreparation {
    CanonicalGone,
    Ready {
        envelope: Box<MessageEnvelope>,
        deferred_policy: bool,
        candidate_required: bool,
        completed: bool,
    },
}

#[derive(Debug)]
pub enum RecoveryPolicyDecision {
    Deliver(Box<NotificationCandidate>),
    Suppressed,
    RetryLater,
    AlreadyCompleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySweepOutcome {
    Completed,
    Pending,
    Missing,
    CanonicalGone,
}

impl IngressAuthority {
    pub(crate) async fn prepare_pending_notification_recovery(
        &self,
        row: &waddle_xmpp::pending_delivery::PendingRow,
    ) -> Result<PendingNotificationPreparation, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        super::super::ingress_uow::run_with_retry(5, || async {
            // A read: it takes nothing from the writer, and every attempt
            // starts a new snapshot that sees what committed before it.
            let mut tx = self
                .uow
                .begin_read_with_timeouts(
                    std::time::Duration::from_millis(100),
                    std::time::Duration::from_millis(250),
                )
                .await?;
            let prepared =
                RecoveryReceiptRepository::prepare_pending_notification(&mut tx, row).await?;
            tx.commit().await?;
            Ok(prepared)
        })
        .await
        .map_err(|failure| failure.last_error)
    }

    pub(crate) async fn settle_pending_notification_recovery(
        &self,
        prepared: &PendingNotificationRecovery,
        policy: RecoveryPolicyDecision,
    ) -> Result<RecoverySweepOutcome, IngressUowError> {
        let candidate = match &policy {
            RecoveryPolicyDecision::Deliver(candidate) => Some(candidate.as_ref()),
            RecoveryPolicyDecision::Suppressed => None,
            RecoveryPolicyDecision::RetryLater => return Ok(RecoverySweepOutcome::Pending),
            RecoveryPolicyDecision::AlreadyCompleted => {
                return Err(IngressUowError::EffectIntentConflict)
            }
        };
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        super::super::ingress_uow::run_with_retry(5, || async {
            let prepared = prepared.clone();
            let candidate = candidate.cloned();
            self.uow
                .write_command(std::time::Duration::from_millis(100), move |write| {
                    let completed =
                        RecoveryReceiptRepository::complete_pending_notification_in_write(
                            write,
                            &prepared,
                            candidate.as_ref(),
                        )?;
                    Ok(Settle::Commit(match completed {
                        RecoveryCompletion::Completed | RecoveryCompletion::AlreadyCompleted => {
                            RecoverySweepOutcome::Completed
                        }
                        RecoveryCompletion::Missing => RecoverySweepOutcome::CanonicalGone,
                    }))
                })
                .await
        })
        .await
        .map_err(|failure| failure.last_error)
    }

    pub async fn prepare_notification_recovery(
        &self,
        recovery: &GroupchatNotificationRecovery,
    ) -> Result<RecoveryPreparation, IngressUowError> {
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        let recovery = recovery.clone();
        self.uow
            .write_command(std::time::Duration::from_millis(100), move |write| {
                prepare_in_write(write.transaction_mut(), &recovery).map(Settle::Commit)
            })
            .await
    }

    /// Apply previously prepared, typed policy evidence after revalidating recorded obligations.
    /// The extra argument keeps policy stores and occupant-secret handling outside this authority.
    pub async fn settle_notification_recovery(
        &self,
        recovery: &GroupchatNotificationRecovery,
        policy: RecoveryPolicyDecision,
    ) -> Result<RecoverySweepOutcome, IngressUowError> {
        if matches!(policy, RecoveryPolicyDecision::RetryLater) {
            return Ok(RecoverySweepOutcome::Pending);
        }
        let admission = self.admission.read().await;
        if self.cancellation.is_cancelled() || !*admission {
            return Err(IngressUowError::AuthorityStopped);
        }
        let recovery = recovery.clone();
        self.uow
            .write_command(std::time::Duration::from_millis(100), move |write| {
                settle_in_write(write, &recovery, &policy)
            })
            .await
    }
}

fn prepare_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    recovery: &GroupchatNotificationRecovery,
) -> Result<RecoveryPreparation, IngressUowError> {
    if !CanonicalMessageRepository::lock_in_write(tx, recovery.message_key)? {
        RecoveryReceiptRepository::delete_in_write(tx, recovery.message_key, &recovery.key)?;
        return Ok(RecoveryPreparation::CanonicalGone);
    }
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, recovery.message_key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let completed =
        RecoveryReceiptRepository::is_completed_in_write(tx, recovery.message_key, &recovery.key)?;
    let intents = unreceipted(tx, recovery)?;
    let deferred_policy = intents.iter().any(is_deferred_policy);
    let candidate_required = intents.iter().any(is_candidate);
    Ok(RecoveryPreparation::Ready {
        envelope: Box::new(envelope),
        deferred_policy,
        candidate_required,
        completed,
    })
}

/// A recovery intent still waiting on its policy decision.
fn is_deferred_policy(intent: &IngressEffectIntent) -> bool {
    matches!(intent, IngressEffectIntent::GroupchatNotificationRecovery { mutation } if mutation.action == GroupchatNotificationRecoveryAction::DeferredPolicy)
}

/// The notification recovery settlement as one write command. Every early
/// return that leaves the recovery unsettled rolls the transaction back, as
/// dropping the interactive transaction did.
fn settle_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    recovery: &GroupchatNotificationRecovery,
    policy: &RecoveryPolicyDecision,
) -> Result<Settle<RecoverySweepOutcome>, IngressUowError> {
    let tx = write.transaction_mut();
    if !CanonicalMessageRepository::lock_in_write(tx, recovery.message_key)? {
        RecoveryReceiptRepository::delete_in_write(tx, recovery.message_key, &recovery.key)?;
        return Ok(Settle::Commit(RecoverySweepOutcome::CanonicalGone));
    }
    let recorded = EffectIntentRepository::load_in_write(tx, recovery.message_key)?;
    if ![
        GroupchatNotificationRecoveryAction::Completed,
        GroupchatNotificationRecoveryAction::DeferredPolicy,
    ]
    .iter()
    .any(|action| recorded.contains(&recovery_intent(recovery, *action)))
    {
        return Ok(Settle::Rollback(RecoverySweepOutcome::Missing));
    }
    let intents = unreceipted(tx, recovery)?;
    let completed =
        RecoveryReceiptRepository::is_completed_in_write(tx, recovery.message_key, &recovery.key)?;
    let candidate_required = intents.iter().any(is_candidate);
    // Older decisions could freeze a candidate for the retraction itself.
    // Confirm the canonical stanza under lock before discharging that intent.
    // Remove this path once no groupchat recovery rows from before #2860 can remain.
    let discarded_retraction = candidate_required
        && matches!(policy, RecoveryPolicyDecision::Suppressed)
        && CanonicalMessageRepository::load_envelope_in_write(tx, recovery.message_key)?
            .is_some_and(|envelope| is_retraction_message(envelope.message()));
    if completed && candidate_required && !discarded_retraction {
        return Ok(Settle::Rollback(RecoverySweepOutcome::Pending));
    }
    let deferred = intents.iter().any(is_deferred_policy);
    let mut evidence = Vec::new();
    if discarded_retraction {
        for intent in intents.iter().filter(|intent| is_candidate(intent)) {
            let receipt = super::receipt_key(intent)?;
            EffectReceiptRepository::record_receipt_in_write(
                tx,
                recovery.message_key,
                receipt.kind,
                &receipt.semantic_identity_hash,
            )?;
        }
    } else if !completed && (candidate_required || deferred) {
        match policy {
            RecoveryPolicyDecision::Deliver(candidate) => {
                if candidate.recipient_bare_jid() != &recovery.key.recipient
                    || candidate.conversation_jid() != &recovery.key.room
                    || candidate.archive_stanza_id() != &recovery.key.archive_stanza_id
                    || candidate.sender_jid() != &recovery.sender_jid
                {
                    return Ok(Settle::Rollback(RecoverySweepOutcome::Missing));
                }
                let outcome = match RecoveryReceiptRepository::insert_candidate_in_write(
                    write,
                    recovery.message_key,
                    candidate,
                    recovery.created_at_ms,
                )? {
                    NotificationCandidateInsertOutcome::Inserted => {
                        NotificationCandidateOutcome::Inserted
                    }
                    NotificationCandidateInsertOutcome::Duplicate => {
                        NotificationCandidateOutcome::Duplicate
                    }
                };
                evidence.push(IngressEffectIntent::NotificationActivityPreview {
                    owner: recovery.key.recipient.clone(),
                    mutation: NotificationActivityMutation::NotificationCandidate {
                        conversation: recovery.key.room.clone(),
                        archive_stanza_id: recovery.key.archive_stanza_id.clone(),
                        outcome,
                    },
                });
            }
            RecoveryPolicyDecision::Suppressed if deferred && !candidate_required => {}
            _ => return Ok(Settle::Rollback(RecoverySweepOutcome::Pending)),
        }
    }
    let tx = write.transaction_mut();
    if RecoveryReceiptRepository::complete_in_write(tx, recovery.message_key, &recovery.key)?
        == RecoveryCompletion::Missing
    {
        return Ok(Settle::Rollback(RecoverySweepOutcome::Missing));
    }
    for intent in intents {
        if let IngressEffectIntent::GroupchatNotificationRecovery { mut mutation } = intent {
            mutation.action = GroupchatNotificationRecoveryAction::Completed;
            evidence.push(IngressEffectIntent::GroupchatNotificationRecovery { mutation });
        }
    }
    settle_recorded_in_write(tx, recovery.message_key, &evidence)?;
    super::execute::terminalize_if_complete_in_write(
        tx,
        recovery.message_key,
        DeliveryExecutionContext::MaintenanceRecovery.into(),
    )?;
    Ok(Settle::Commit(RecoverySweepOutcome::Completed))
}

fn is_candidate(intent: &IngressEffectIntent) -> bool {
    matches!(
        intent,
        IngressEffectIntent::NotificationActivityPreview {
            mutation: NotificationActivityMutation::NotificationCandidate {
                outcome: NotificationCandidateOutcome::Inserted,
                ..
            },
            ..
        }
    )
}

fn unreceipted(
    tx: &mut WriteTransaction<'_, '_>,
    recovery: &GroupchatNotificationRecovery,
) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
    let mut pending = Vec::new();
    for intent in EffectIntentRepository::load_in_write(tx, recovery.message_key)? {
        let matches = match &intent {
            IngressEffectIntent::GroupchatNotificationRecovery { mutation } => {
                mutation.recipient == recovery.key.recipient
                    && mutation.room == recovery.key.room
                    && mutation.archive_stanza_id == recovery.key.archive_stanza_id
                    && mutation.thread_id.as_ref().map(|thread| thread.as_str())
                        == recovery.key.thread_id.as_deref()
                    && mutation.sender == recovery.sender_jid
                    && mutation.is_live_occupant == recovery.is_live_occupant
                    && mutation.room_members_only == recovery.room_members_only
                    && mutation.sender_can_broadcast_channel_mention
                        == recovery.sender_can_broadcast_channel_mention
                    && mutation.created_at_ms == recovery.created_at_ms
                    && matches!(
                        mutation.action,
                        GroupchatNotificationRecoveryAction::Completed
                            | GroupchatNotificationRecoveryAction::DeferredPolicy
                    )
            }
            IngressEffectIntent::NotificationActivityPreview {
                owner,
                mutation:
                    NotificationActivityMutation::NotificationCandidate {
                        conversation,
                        archive_stanza_id,
                        ..
                    },
            } => {
                *owner == recovery.key.recipient
                    && *conversation == recovery.key.room
                    && *archive_stanza_id == recovery.key.archive_stanza_id
            }
            _ => false,
        };
        if matches {
            let receipt = super::receipt_key(&intent)?;
            if !EffectReceiptRepository::contains_in_write(
                tx,
                recovery.message_key,
                receipt.kind,
                &receipt.semantic_identity_hash,
            )? {
                pending.push(intent);
            }
        }
    }
    Ok(pending)
}

pub(crate) fn recovery_intent(
    recovery: &GroupchatNotificationRecovery,
    action: GroupchatNotificationRecoveryAction,
) -> IngressEffectIntent {
    IngressEffectIntent::GroupchatNotificationRecovery {
        mutation: waddle_xmpp::ingress::GroupchatNotificationRecoveryMutation {
            recipient: recovery.key.recipient.clone(),
            room: recovery.key.room.clone(),
            thread_id: recovery.key.thread_id.as_ref().map(|thread| {
                waddle_xmpp_core::mam::ThreadId::try_new(thread.clone())
                    .expect("validated recovery thread")
            }),
            archive_stanza_id: recovery.key.archive_stanza_id.clone(),
            sender: recovery.sender_jid.clone(),
            is_live_occupant: recovery.is_live_occupant,
            room_members_only: recovery.room_members_only,
            sender_can_broadcast_channel_mention: recovery.sender_can_broadcast_channel_mention,
            created_at_ms: recovery.created_at_ms,
            action,
        },
    }
}
