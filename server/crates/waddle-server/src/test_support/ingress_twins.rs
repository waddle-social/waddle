//! Runs one scenario of repository steps through the awaited ingress
//! repositories or through their synchronous twins, so a suite can assert
//! that both leave the same outcomes and the same rows.
//!
//! The twins serve the commit transaction once it runs as one writer closure;
//! until then this is their only caller.

use jid::BareJid;
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, NormalizedTarget, SemanticDigest};
use waddle_xmpp_core::xep0359::OriginId;

use crate::ingress::commit_room::{
    assert_snapshot_coordinates, assert_snapshot_coordinates_in_write,
};
use crate::ingress::commit_stream::{self, StreamAttempt};
use crate::ingress::durable::recovery_completed_in_write;
use crate::ingress::principal::{assert_admission, assert_admission_in_write};
use crate::ingress::{EffectReceiptKey, IngressStreamIdentity, IngressSubmission};
use crate::ingress_substrate::MessageEnvelope;
use crate::ingress_uow::{
    CanonicalMessageRepository, CapturedRoomSource, DeliveryProgressRepository,
    EffectIntentRepository, EffectReceiptRepository, InboxRepository, IngressUnitOfWork,
    IngressUowError, IngressUowTransaction, IngressWrite, MamArchiveRepository,
    PolicyDiscardReason, RoomObservationRepository, RoomPublication, Settle,
};
use crate::server::routes::interpret::effects::room::PlannedGroupchatNotificationRecovery;
use waddle_xmpp::inbox::{InboxEntry, ReadThrough};
use waddle_xmpp::ingress::InboxProjectionMutation;
use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage, ArchivedTombstone};
use waddle_xmpp_core::mam::ThreadId;
use waddle_xmpp_core::xep0359::StanzaId;

/// Which implementation a scenario runs through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// An interactive transaction and the awaited repository functions.
    Awaited,
    /// One writer closure and the synchronous twins.
    Closure,
}

/// One repository call of a scenario.
pub enum Step {
    /// A statement the scenario needs outside the repositories, such as a
    /// session, grant or account row.
    Sql {
        sql: String,
    },
    AssertAdmission {
        submission: Box<IngressSubmission>,
    },
    /// Lock the stream `identity` names; the attempt it answers is kept for
    /// a later [`Step::FinishStream`] of the same run.
    LockStream {
        identity: IngressStreamIdentity,
    },
    FinishStream {
        key: MessageKey,
    },
    RecordMessage {
        key: MessageKey,
        digest: SemanticDigest,
        envelope: Option<MessageEnvelope>,
    },
    ResolveAlias {
        sender: BareJid,
        target: NormalizedTarget,
        origin: OriginId,
        digest: SemanticDigest,
        mint: MessageKey,
    },
    AssertRelayedAlias {
        key: MessageKey,
        sender: BareJid,
        target: NormalizedTarget,
        origin: OriginId,
        digest: SemanticDigest,
    },
    RecordRoomEnvelope {
        key: MessageKey,
        envelope: MessageEnvelope,
    },
    ClearTerminal {
        key: MessageKey,
    },
    Reconcile {
        key: MessageKey,
        planned: Vec<IngressEffectIntent>,
        existing_authority: bool,
    },
    RecordReceipt {
        key: MessageKey,
        intent: IngressEffectIntent,
    },
    ReceiptsComplete {
        key: MessageKey,
    },
    PolicyDiscard {
        key: MessageKey,
        intent: IngressEffectIntent,
    },
    LoadProgress {
        key: MessageKey,
    },
    StorageHintSettle {
        key: MessageKey,
        intent: IngressEffectIntent,
    },
    RepairInvitation {
        key: MessageKey,
        recorded: Vec<IngressEffectIntent>,
        pending: Vec<IngressEffectIntent>,
    },
    /// Fence the room generation the submission's manifest snapshot names.
    AssertSnapshot {
        submission: Box<IngressSubmission>,
    },
    LockSequences {
        archives: Vec<BareJid>,
    },
    StoreArchive {
        archive: BareJid,
        message: Box<ArchivedMessage>,
        expectation: ArchiveExpectation,
    },
    ReplaceWithTombstone {
        archive: BareJid,
        target: StanzaId,
        tombstone: ArchivedTombstone,
    },
    ApplyInbox {
        key: MessageKey,
        owner: BareJid,
        entry: Box<InboxEntry>,
        increment_unread: bool,
    },
    ApplyInboxWithRecovery {
        key: MessageKey,
        owner: BareJid,
        entry: Box<InboxEntry>,
        increment_unread: bool,
        recovery: Box<PlannedGroupchatNotificationRecovery>,
    },
    MarkInboxRead {
        key: MessageKey,
        owner: BareJid,
        channel: BareJid,
        thread: Option<ThreadId>,
        through: ReadThrough,
    },
    ApplyCallThread {
        key: MessageKey,
        owner: BareJid,
        mutation: Box<InboxProjectionMutation>,
    },
    RecoveryCompleted {
        key: MessageKey,
        recovery: Box<PlannedGroupchatNotificationRecovery>,
        recorded: Vec<IngressEffectIntent>,
    },
    /// Capture a room message for observation.
    Capture {
        key: MessageKey,
        room: BareJid,
        message: Box<xmpp_parsers::message::Message>,
        sender: BareJid,
        intents: Vec<IngressEffectIntent>,
        observed_at: chrono::DateTime<chrono::Utc>,
        correction_target: Option<StanzaId>,
    },
    /// Retract the observed source a tombstone targets.
    Retract {
        room: BareJid,
        target: StanzaId,
        now_ms: i64,
    },
    AssertPublication {
        publication: Box<RoomPublication>,
    },
    /// Apply every durable effect of `plan` as the commit does.
    ApplyDurable {
        key: MessageKey,
        plan: Box<crate::ingress::IngressPlan>,
        recorded: Vec<IngressEffectIntent>,
        sender: BareJid,
        publication: Option<Box<RoomPublication>>,
    },
    MarkPublished {
        id: uuid::Uuid,
        now_ms: i64,
    },
}

/// Run `steps` in one transaction through `via`, and commit. The answer is
/// one rendering of each step's outcome; the first error rolls everything back
/// and is the answer.
pub async fn run_steps_for_test(
    uow: &IngressUnitOfWork,
    via: Via,
    steps: Vec<Step>,
) -> Result<Vec<String>, IngressUowError> {
    match via {
        Via::Awaited => {
            let mut tx = uow.begin().await?;
            let mut outcomes = Vec::new();
            let mut attempt = None;
            for step in &steps {
                outcomes.push(step_awaited(&mut tx, step, &mut attempt).await?);
            }
            tx.commit().await?;
            Ok(outcomes)
        }
        Via::Closure => {
            uow.write_command_default(move |write| {
                let mut outcomes = Vec::new();
                let mut attempt = None;
                for step in &steps {
                    outcomes.push(step_in_write(write, step, &mut attempt)?);
                }
                Ok(Settle::Commit(outcomes))
            })
            .await
        }
    }
}

/// One rendering of what an application of the durable effects reports.
fn render_applied(
    plan: &crate::ingress::IngressPlan,
    applied: &crate::ingress::durable::AppliedDurable,
) -> String {
    let inbox: Vec<_> = (0..plan.plan.len())
        .map(|index| {
            applied
                .outcomes
                .inbox(crate::ingress::effects::ProjectionRef(index))
        })
        .collect();
    format!(
        "archives {:?} receipts {:?} inbox {inbox:?}",
        applied.archives, applied.receipts
    )
}

fn receipt_of(intent: &IngressEffectIntent) -> Result<EffectReceiptKey, IngressUowError> {
    crate::ingress::receipt_key(intent)
}

async fn step_awaited(
    tx: &mut IngressUowTransaction<'_>,
    step: &Step,
    attempt: &mut Option<StreamAttempt>,
) -> Result<String, IngressUowError> {
    Ok(match step {
        Step::Sql { sql } => {
            tx.transaction_mut().execute(sql, ()).await?;
            "executed".to_owned()
        }
        Step::AssertAdmission { submission } => {
            assert_admission(tx, submission).await?;
            "admitted".to_owned()
        }
        Step::LockStream { identity } => {
            *attempt = commit_stream::lock_stream(tx, identity).await?;
            format!("{attempt:?}")
        }
        Step::FinishStream { key } => {
            commit_stream::finish_stream(tx, attempt.as_ref(), *key).await?;
            "finished".to_owned()
        }
        Step::RecordMessage {
            key,
            digest,
            envelope,
        } => {
            CanonicalMessageRepository::record_message(tx, *key, digest, envelope.as_ref()).await?;
            "recorded".to_owned()
        }
        Step::ResolveAlias {
            sender,
            target,
            origin,
            digest,
            mint,
        } => {
            let mint = *mint;
            let resolution = CanonicalMessageRepository::resolve_and_record_alias(
                tx,
                sender,
                target,
                origin,
                digest,
                move || mint,
            )
            .await?;
            format!("{resolution:?}")
        }
        Step::AssertRelayedAlias {
            key,
            sender,
            target,
            origin,
            digest,
        } => {
            CanonicalMessageRepository::assert_relayed_alias(
                tx, *key, sender, target, origin, digest,
            )
            .await?;
            "asserted".to_owned()
        }
        Step::RecordRoomEnvelope { key, envelope } => {
            CanonicalMessageRepository::record_room_canonical_envelope(tx, *key, envelope).await?;
            "recorded".to_owned()
        }
        Step::ClearTerminal { key } => {
            CanonicalMessageRepository::clear_terminal(tx, *key).await?;
            "cleared".to_owned()
        }
        Step::Reconcile {
            key,
            planned,
            existing_authority,
        } => format!(
            "{:?}",
            EffectIntentRepository::reconcile(tx, *key, planned, *existing_authority).await?
        ),
        Step::RecordReceipt { key, intent } => {
            let receipt = receipt_of(intent)?;
            EffectReceiptRepository::record_receipt(
                tx,
                *key,
                receipt.kind,
                &receipt.semantic_identity_hash,
            )
            .await?;
            "receipted".to_owned()
        }
        Step::ReceiptsComplete { key } => EffectReceiptRepository::receipts_complete(tx, *key)
            .await?
            .to_string(),
        Step::PolicyDiscard { key, intent } => {
            let receipt = receipt_of(intent)?;
            EffectReceiptRepository::record_policy_discard(
                tx,
                *key,
                &receipt,
                PolicyDiscardReason::StorageHintForbidsHandoff,
            )
            .await?;
            "discarded".to_owned()
        }
        Step::LoadProgress { key } => {
            format!(
                "{:?}",
                DeliveryProgressRepository::load_all(tx, *key).await?
            )
        }
        Step::StorageHintSettle { key, intent } => {
            let receipt = receipt_of(intent)?;
            crate::ingress::storage_hint::settle(tx, *key, intent, &receipt).await?;
            "settled".to_owned()
        }
        Step::RepairInvitation {
            key,
            recorded,
            pending,
        } => {
            let mut pending = pending.clone();
            crate::ingress::commit::reconcile_invitation_delivery_receipts(
                tx,
                *key,
                recorded,
                &mut pending,
            )
            .await?;
            format!("{pending:?}")
        }
        Step::AssertSnapshot { submission } => {
            assert_snapshot_coordinates(tx, submission).await?;
            "fenced".to_owned()
        }
        Step::LockSequences { archives } => {
            MamArchiveRepository::lock_sequences(tx, archives).await?;
            "locked".to_owned()
        }
        Step::StoreArchive {
            archive,
            message,
            expectation,
        } => format!(
            "{:?}",
            MamArchiveRepository::store(tx, archive, message, expectation.clone()).await?
        ),
        Step::ReplaceWithTombstone {
            archive,
            target,
            tombstone,
        } => {
            MamArchiveRepository::replace_with_tombstone(tx, archive, target, tombstone).await?;
            "replaced".to_owned()
        }
        Step::ApplyInbox {
            key,
            owner,
            entry,
            increment_unread,
        } => format!(
            "{:?}",
            InboxRepository::apply_once(tx, *key, owner, *entry.clone(), *increment_unread).await?
        ),
        Step::ApplyInboxWithRecovery {
            key,
            owner,
            entry,
            increment_unread,
            recovery,
        } => format!(
            "{:?}",
            InboxRepository::upsert_with_groupchat_notification_recovery(
                tx,
                *key,
                owner,
                *entry.clone(),
                *increment_unread,
                *recovery.clone(),
            )
            .await?
        ),
        Step::MarkInboxRead {
            key,
            owner,
            channel,
            thread,
            through,
        } => format!(
            "{:?}",
            InboxRepository::mark_read(tx, *key, owner, channel, thread.as_ref(), *through).await?
        ),
        Step::ApplyCallThread {
            key,
            owner,
            mutation,
        } => {
            InboxRepository::apply_call_thread(tx, *key, owner, mutation).await?;
            "applied".to_owned()
        }
        Step::RecoveryCompleted {
            key,
            recovery,
            recorded,
        } => crate::ingress::durable::recovery_completed(tx, *key, recovery, recorded)
            .await?
            .to_string(),
        Step::Capture {
            key,
            room,
            message,
            sender,
            intents,
            observed_at,
            correction_target,
        } => {
            RoomObservationRepository::capture(
                tx,
                CapturedRoomSource {
                    key: *key,
                    room,
                    message,
                    sender,
                    intents,
                    observed_at: *observed_at,
                    correction_target: correction_target.as_ref(),
                },
            )
            .await?;
            "captured".to_owned()
        }
        Step::Retract {
            room,
            target,
            now_ms,
        } => {
            RoomObservationRepository::retract(tx, room, target, *now_ms).await?;
            "retracted".to_owned()
        }
        Step::AssertPublication { publication } => {
            RoomObservationRepository::assert_publication(tx, publication)
                .await?
                .to_string()
        }
        Step::MarkPublished { id, now_ms } => {
            RoomObservationRepository::mark_published(tx, id, *now_ms)
                .await?
                .to_string()
        }
        Step::ApplyDurable {
            key,
            plan,
            recorded,
            sender,
            publication,
        } => render_applied(
            plan,
            &crate::ingress::durable::apply_durable(
                tx,
                *key,
                plan,
                recorded,
                sender,
                publication.as_deref(),
            )
            .await?,
        ),
    })
}

fn step_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    step: &Step,
    attempt: &mut Option<StreamAttempt>,
) -> Result<String, IngressUowError> {
    let tx = write.transaction_mut();
    Ok(match step {
        Step::Sql { sql } => {
            tx.execute(sql, ())?;
            "executed".to_owned()
        }
        Step::AssertAdmission { submission } => {
            assert_admission_in_write(write, submission)?;
            "admitted".to_owned()
        }
        Step::LockStream { identity } => {
            *attempt = commit_stream::lock_stream_in_write(tx, identity)?;
            format!("{attempt:?}")
        }
        Step::FinishStream { key } => {
            commit_stream::finish_stream_in_write(tx, attempt.as_ref(), *key)?;
            "finished".to_owned()
        }
        Step::RecordMessage {
            key,
            digest,
            envelope,
        } => {
            CanonicalMessageRepository::record_message_in_write(
                tx,
                *key,
                digest,
                envelope.as_ref(),
            )?;
            "recorded".to_owned()
        }
        Step::ResolveAlias {
            sender,
            target,
            origin,
            digest,
            mint,
        } => {
            let mint = *mint;
            let resolution = CanonicalMessageRepository::resolve_and_record_alias_in_write(
                tx,
                sender,
                target,
                origin,
                digest,
                move || mint,
            )?;
            format!("{resolution:?}")
        }
        Step::AssertRelayedAlias {
            key,
            sender,
            target,
            origin,
            digest,
        } => {
            CanonicalMessageRepository::assert_relayed_alias_in_write(
                tx, *key, sender, target, origin, digest,
            )?;
            "asserted".to_owned()
        }
        Step::RecordRoomEnvelope { key, envelope } => {
            CanonicalMessageRepository::record_room_canonical_envelope_in_write(
                tx, *key, envelope,
            )?;
            "recorded".to_owned()
        }
        Step::ClearTerminal { key } => {
            CanonicalMessageRepository::clear_terminal_in_write(tx, *key)?;
            "cleared".to_owned()
        }
        Step::Reconcile {
            key,
            planned,
            existing_authority,
        } => format!(
            "{:?}",
            EffectIntentRepository::reconcile_in_write(tx, *key, planned, *existing_authority)?
        ),
        Step::RecordReceipt { key, intent } => {
            let receipt = receipt_of(intent)?;
            EffectReceiptRepository::record_receipt_in_write(
                tx,
                *key,
                receipt.kind,
                &receipt.semantic_identity_hash,
            )?;
            "receipted".to_owned()
        }
        Step::ReceiptsComplete { key } => {
            EffectReceiptRepository::receipts_complete_in_write(tx, *key)?.to_string()
        }
        Step::PolicyDiscard { key, intent } => {
            let receipt = receipt_of(intent)?;
            EffectReceiptRepository::record_policy_discard_in_write(
                tx,
                *key,
                &receipt,
                PolicyDiscardReason::StorageHintForbidsHandoff,
            )?;
            "discarded".to_owned()
        }
        Step::LoadProgress { key } => {
            format!(
                "{:?}",
                DeliveryProgressRepository::load_all_in_write(tx, *key)?
            )
        }
        Step::StorageHintSettle { key, intent } => {
            let receipt = receipt_of(intent)?;
            crate::ingress::storage_hint::settle_in_write(tx, *key, intent, &receipt)?;
            "settled".to_owned()
        }
        Step::RepairInvitation {
            key,
            recorded,
            pending,
        } => {
            let mut pending = pending.clone();
            crate::ingress::commit::reconcile_invitation_delivery_receipts_in_write(
                tx,
                *key,
                recorded,
                &mut pending,
            )?;
            format!("{pending:?}")
        }
        Step::AssertSnapshot { submission } => {
            assert_snapshot_coordinates_in_write(tx, submission)?;
            "fenced".to_owned()
        }
        Step::LockSequences { archives } => {
            MamArchiveRepository::lock_sequences_in_write(tx, archives)?;
            "locked".to_owned()
        }
        Step::StoreArchive {
            archive,
            message,
            expectation,
        } => format!(
            "{:?}",
            MamArchiveRepository::store_in_write(tx, archive, message, expectation.clone())?
        ),
        Step::ReplaceWithTombstone {
            archive,
            target,
            tombstone,
        } => {
            MamArchiveRepository::replace_with_tombstone_in_write(tx, archive, target, tombstone)?;
            "replaced".to_owned()
        }
        Step::ApplyInbox {
            key,
            owner,
            entry,
            increment_unread,
        } => format!(
            "{:?}",
            InboxRepository::apply_once_in_write(
                tx,
                *key,
                owner,
                *entry.clone(),
                *increment_unread
            )?
        ),
        Step::ApplyInboxWithRecovery {
            key,
            owner,
            entry,
            increment_unread,
            recovery,
        } => format!(
            "{:?}",
            InboxRepository::upsert_with_groupchat_notification_recovery_in_write(
                tx,
                *key,
                owner,
                *entry.clone(),
                *increment_unread,
                *recovery.clone(),
            )?
        ),
        Step::MarkInboxRead {
            key,
            owner,
            channel,
            thread,
            through,
        } => format!(
            "{:?}",
            InboxRepository::mark_read_in_write(
                tx,
                *key,
                owner,
                channel,
                thread.as_ref(),
                *through
            )?
        ),
        Step::ApplyCallThread {
            key,
            owner,
            mutation,
        } => {
            InboxRepository::apply_call_thread_in_write(tx, *key, owner, mutation)?;
            "applied".to_owned()
        }
        Step::RecoveryCompleted {
            key,
            recovery,
            recorded,
        } => recovery_completed_in_write(tx, *key, recovery, recorded)?.to_string(),
        Step::Capture {
            key,
            room,
            message,
            sender,
            intents,
            observed_at,
            correction_target,
        } => {
            RoomObservationRepository::capture_in_write(
                tx,
                CapturedRoomSource {
                    key: *key,
                    room,
                    message,
                    sender,
                    intents,
                    observed_at: *observed_at,
                    correction_target: correction_target.as_ref(),
                },
            )?;
            "captured".to_owned()
        }
        Step::Retract {
            room,
            target,
            now_ms,
        } => {
            RoomObservationRepository::retract_in_write(tx, room, target, *now_ms)?;
            "retracted".to_owned()
        }
        Step::AssertPublication { publication } => {
            RoomObservationRepository::assert_publication_in_write(tx, publication)?.to_string()
        }
        Step::MarkPublished { id, now_ms } => {
            RoomObservationRepository::mark_published_in_write(tx, id, *now_ms)?.to_string()
        }
        Step::ApplyDurable {
            key,
            plan,
            recorded,
            sender,
            publication,
        } => render_applied(
            plan,
            &crate::ingress::durable::apply_durable_in_write(
                write,
                *key,
                plan,
                recorded,
                sender,
                publication.as_deref(),
            )?,
        ),
    })
}

/// What a write closure reads of the unit of work's shared state: whether the
/// host-grant gate holds an attachment and whether room observation is
/// enabled.
pub async fn write_view_for_test(uow: &IngressUnitOfWork) -> Result<(bool, bool), IngressUowError> {
    uow.write_command_default(|write| {
        Ok(Settle::Rollback((
            write.host_grant_attachment().is_some(),
            write.room_observers_enabled(),
        )))
    })
    .await
}

/// Enable room observation on `uow`, as binding the room observers does.
pub fn enable_room_observers_for_test(uow: &IngressUnitOfWork) {
    uow.enable_room_observations();
}
