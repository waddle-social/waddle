//! Transactional writes and their exact durable completion receipts.
use super::decision::EffectReceiptKey;
use crate::ingress_substrate::EffectReceiptKind;
use crate::ingress_uow::CapturedRoomSource;
#[cfg(feature = "test-support")]
use crate::ingress_uow::IngressWrite;
use crate::ingress_uow::RoomObservationRepository;
use crate::ingress_uow::RoomPublication;
use crate::ingress_uow::{
    EffectReceiptRepository, InboxRepository, IngressUowError, IngressUowTransaction,
    MamArchiveRepository,
};
use crate::server::routes::interpret::effects::direct::DurableDirectEffect;
use crate::server::routes::interpret::effects::room::DurableRoomEffect;
use crate::server::routes::interpret::effects::room::PlannedGroupchatNotificationRecovery;
use crate::server::routes::interpret::effects::{
    AppliedDurableEffects, DurableEffect, DurableOutcome, Effect, ExternalEffect, IngressPlan,
    PlanEffectDependency, PlannedEffect, ProjectionRef,
};
use sha2::{Digest, Sha256};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};
use waddle_xmpp::mam::{ArchivedMessage, MamTxStoreOutcome};
use waddle_xmpp_core::xep0359::StanzaId;
pub(crate) struct AppliedDurable {
    pub archives: Vec<(PlanEffectDependency, MamTxStoreOutcome)>,
    pub outcomes: AppliedDurableEffects,
    pub receipts: Vec<EffectReceiptKey>,
}

pub(crate) fn receipt_key(
    intent: &IngressEffectIntent,
) -> Result<EffectReceiptKey, IngressUowError> {
    let kind = intent.with_encoded_v1(|kind, _| kind)?;
    Ok(EffectReceiptKey {
        kind: EffectReceiptKind::from_storage(kind),
        semantic_identity_hash: Sha256::digest(intent.semantic_key().storage_identity().as_bytes())
            .into(),
    })
}
pub(super) fn external_receipts(
    external: &[ExternalEffect],
    intents: &[IngressEffectIntent],
) -> Result<Vec<Vec<EffectReceiptKey>>, IngressUowError> {
    super::receipts::external_receipts(external, intents)
}
/// The archives whose counter rows the plan's durable effects lock.
fn archives_to_lock(plan: &IngressPlan) -> Vec<jid::BareJid> {
    plan.plan
        .iter()
        .filter_map(|planned| match &planned.effect {
            Effect::Durable(DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                archive,
                ..
            }))
            | Effect::Durable(DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
                room: archive,
                ..
            })) => Some(archive.clone()),
            _ => None,
        })
        .collect()
}

/// What the effect loop does with one planned durable effect.
enum Disposition {
    /// An inbox projection the recorded intents do not name.
    Skip,
    /// A retraction discharges this obligation without applying it.
    Swallowed,
    Apply,
}

fn disposition(
    plan: &IngressPlan,
    planned: &PlannedEffect,
    effect: &DurableEffect,
    archives: &[(PlanEffectDependency, MamTxStoreOutcome)],
) -> Disposition {
    if matches!(
        effect,
        DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox { .. })
            | DurableEffect::Direct(
                DurableDirectEffect::ProjectInbox { .. }
                    | DurableDirectEffect::DmCallThreadProjection { .. }
                    | DurableDirectEffect::MarkInboxRead { .. }
            )
    ) && !plan
        .intents
        .iter()
        .any(|intent| corresponds(effect, intent))
    {
        return Disposition::Skip;
    }
    let archive_effect = matches!(
        effect,
        DurableEffect::Direct(DurableDirectEffect::ArchiveDirect { .. })
            | DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat { .. })
    );
    if !archive_effect && super::suppression::tombstone_swallowed(planned, archives) {
        // Receipt it too, including intents introduced by a duplicate replan.
        return Disposition::Swallowed;
    }
    Disposition::Apply
}

/// The room archive effect whose first storing is also captured for
/// observation, and the correction it names.
struct ObservedCapture<'a> {
    correction_target: Option<&'a StanzaId>,
}

fn observed_capture<'a>(
    effect: &'a DurableEffect,
    outcome: &MamTxStoreOutcome,
    observers_enabled: bool,
    publication: Option<&RoomPublication>,
) -> Option<ObservedCapture<'a>> {
    if !(observers_enabled
        && matches!(effect, DurableEffect::Room(_))
        && matches!(outcome, MamTxStoreOutcome::Inserted { .. })
        && publication.is_none())
    {
        return None;
    }
    let correction_target = match effect {
        DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
            correction_target, ..
        }) => correction_target.as_ref(),
        _ => None,
    };
    Some(ObservedCapture { correction_target })
}

fn archived_dependency(archive: &jid::BareJid, message: &ArchivedMessage) -> PlanEffectDependency {
    PlanEffectDependency::AfterArchive {
        archive: archive.clone(),
        minted: StanzaId::new(message.id.clone(), archive.clone().into()),
    }
}

/// The receipts of every recorded intent the applied effects completed.
fn completed_receipts(
    plan: &IngressPlan,
    completed: &[&DurableEffect],
) -> Result<Vec<EffectReceiptKey>, IngressUowError> {
    plan.intents
        .iter()
        .filter(|intent| durable_intent_complete(completed, intent))
        .map(receipt_key)
        .collect()
}

fn note_receipt(applied: &mut AppliedDurable, receipt: EffectReceiptKey) {
    if !applied.receipts.contains(&receipt) {
        applied.receipts.push(receipt);
    }
}

fn empty_applied() -> AppliedDurable {
    AppliedDurable {
        archives: Vec::new(),
        outcomes: AppliedDurableEffects::default(),
        receipts: Vec::new(),
    }
}

pub(crate) async fn apply_durable(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    plan: &IngressPlan,
    recorded: &[IngressEffectIntent],
    sender: &jid::BareJid,
    publication: Option<&RoomPublication>,
) -> Result<AppliedDurable, IngressUowError> {
    let mut applied = empty_applied();
    let mut completed = Vec::new();
    // Counter locks precede every durable mutation, in canonical archive order
    // (RFC 0018 §3.7): the plan's own effect order differs between a message and
    // its reply, which would otherwise deadlock on the two counter rows.
    MamArchiveRepository::lock_sequences(tx, &archives_to_lock(plan)).await?;
    if let Some(publication) = publication {
        if !RoomObservationRepository::assert_publication(tx, publication).await? {
            return Err(IngressUowError::PrincipalAssertionFailed);
        }
    }
    for (index, planned) in plan.plan.iter().enumerate() {
        let Effect::Durable(effect) = &planned.effect else {
            continue;
        };
        match disposition(plan, planned, effect, &applied.archives) {
            Disposition::Skip => continue,
            Disposition::Swallowed => {
                completed.push(effect);
                continue;
            }
            Disposition::Apply => {}
        }
        match effect {
            DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                archive, message, ..
            })
            | DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
                room: archive,
                message,
                ..
            }) => {
                let expectation =
                    super::archive_authority::expectation(key, recorded, archive, message);
                let outcome =
                    MamArchiveRepository::store(tx, archive, message, expectation).await?;
                super::archive_authority::finalize(
                    tx,
                    key,
                    &plan.intents,
                    archive,
                    message,
                    &outcome,
                )
                .await?;
                if let Some(capture) =
                    observed_capture(effect, &outcome, tx.room_observers_enabled(), publication)
                {
                    RoomObservationRepository::capture(
                        tx,
                        CapturedRoomSource {
                            key,
                            room: archive,
                            message: &plan.sanitized_message,
                            sender,
                            intents: &plan.intents,
                            observed_at: message.timestamp,
                            correction_target: capture.correction_target,
                        },
                    )
                    .await?;
                }
                applied
                    .archives
                    .push((archived_dependency(archive, message), outcome));
            }
            DurableEffect::Direct(DurableDirectEffect::ProjectInbox {
                owner,
                entry,
                increment_unread,
            }) => {
                let entry =
                    InboxRepository::apply_once(tx, key, owner, *entry.clone(), *increment_unread)
                        .await?;
                applied
                    .outcomes
                    .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
            }
            DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox {
                owner,
                entry,
                is_recipient,
                recovery,
                ..
            }) => {
                let entry = if let Some(recovery) = recovery.as_ref() {
                    if recovery_completed(tx, key, recovery, recorded).await? {
                        InboxRepository::apply_once(tx, key, owner, *entry.clone(), *is_recipient)
                            .await?
                    } else {
                        InboxRepository::upsert_with_groupchat_notification_recovery(
                            tx,
                            key,
                            owner,
                            *entry.clone(),
                            *is_recipient,
                            recovery.clone(),
                        )
                        .await?
                    }
                } else {
                    InboxRepository::apply_once(tx, key, owner, *entry.clone(), *is_recipient)
                        .await?
                };
                applied
                    .outcomes
                    .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
            }

            DurableEffect::Direct(DurableDirectEffect::MarkInboxRead {
                owner,
                channel,
                thread,
                through,
            }) => {
                if let Some(entry) =
                    InboxRepository::mark_read(tx, key, owner, channel, thread.as_ref(), *through)
                        .await?
                {
                    applied
                        .outcomes
                        .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
                }
            }
            DurableEffect::Direct(DurableDirectEffect::RetractionTombstone {
                archive,
                target,
                tombstone,
            }) => {
                MamArchiveRepository::replace_with_tombstone(tx, archive, target, tombstone)
                    .await?;
                if tx.room_observers_enabled() {
                    RoomObservationRepository::retract(tx, archive, target, crate::time::now_ms())
                        .await?;
                }
            }
            DurableEffect::Direct(DurableDirectEffect::DmCallThreadProjection {
                owner,
                mutation,
            }) => InboxRepository::apply_call_thread(tx, key, owner, mutation).await?,
        }
        completed.push(effect);
    }
    for receipt in completed_receipts(plan, &completed)? {
        EffectReceiptRepository::record_receipt(
            tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )
        .await?;
        note_receipt(&mut applied, receipt);
    }
    if let Some(publication) = publication {
        RoomObservationRepository::mark_published(tx, &publication.id, crate::time::now_ms())
            .await?;
    }
    Ok(applied)
}

/// [`apply_durable`] inside a synchronous write closure: the same statements
/// in the same order, sharing the loop's decisions.
#[cfg(feature = "test-support")]
pub(crate) fn apply_durable_in_write(
    write: &mut IngressWrite<'_, '_, '_>,
    key: MessageKey,
    plan: &IngressPlan,
    recorded: &[IngressEffectIntent],
    sender: &jid::BareJid,
    publication: Option<&RoomPublication>,
) -> Result<AppliedDurable, IngressUowError> {
    let observers_enabled = write.room_observers_enabled();
    let tx = write.transaction_mut();
    let mut applied = empty_applied();
    let mut completed = Vec::new();
    MamArchiveRepository::lock_sequences_in_write(tx, &archives_to_lock(plan))?;
    if let Some(publication) = publication {
        if !RoomObservationRepository::assert_publication_in_write(tx, publication)? {
            return Err(IngressUowError::PrincipalAssertionFailed);
        }
    }
    for (index, planned) in plan.plan.iter().enumerate() {
        let Effect::Durable(effect) = &planned.effect else {
            continue;
        };
        match disposition(plan, planned, effect, &applied.archives) {
            Disposition::Skip => continue,
            Disposition::Swallowed => {
                completed.push(effect);
                continue;
            }
            Disposition::Apply => {}
        }
        match effect {
            DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                archive, message, ..
            })
            | DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
                room: archive,
                message,
                ..
            }) => {
                let expectation =
                    super::archive_authority::expectation(key, recorded, archive, message);
                let outcome =
                    MamArchiveRepository::store_in_write(tx, archive, message, expectation)?;
                super::archive_authority::finalize_in_write(
                    tx,
                    key,
                    &plan.intents,
                    archive,
                    message,
                    &outcome,
                )?;
                if let Some(capture) =
                    observed_capture(effect, &outcome, observers_enabled, publication)
                {
                    RoomObservationRepository::capture_in_write(
                        tx,
                        CapturedRoomSource {
                            key,
                            room: archive,
                            message: &plan.sanitized_message,
                            sender,
                            intents: &plan.intents,
                            observed_at: message.timestamp,
                            correction_target: capture.correction_target,
                        },
                    )?;
                }
                applied
                    .archives
                    .push((archived_dependency(archive, message), outcome));
            }
            DurableEffect::Direct(DurableDirectEffect::ProjectInbox {
                owner,
                entry,
                increment_unread,
            }) => {
                let entry = InboxRepository::apply_once_in_write(
                    tx,
                    key,
                    owner,
                    *entry.clone(),
                    *increment_unread,
                )?;
                applied
                    .outcomes
                    .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
            }
            DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox {
                owner,
                entry,
                is_recipient,
                recovery,
                ..
            }) => {
                let entry = match recovery.as_ref() {
                    Some(recovery)
                        if !recovery_completed_in_write(tx, key, recovery, recorded)? =>
                    {
                        InboxRepository::upsert_with_groupchat_notification_recovery_in_write(
                            tx,
                            key,
                            owner,
                            *entry.clone(),
                            *is_recipient,
                            recovery.clone(),
                        )?
                    }
                    _ => InboxRepository::apply_once_in_write(
                        tx,
                        key,
                        owner,
                        *entry.clone(),
                        *is_recipient,
                    )?,
                };
                applied
                    .outcomes
                    .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
            }
            DurableEffect::Direct(DurableDirectEffect::MarkInboxRead {
                owner,
                channel,
                thread,
                through,
            }) => {
                if let Some(entry) = InboxRepository::mark_read_in_write(
                    tx,
                    key,
                    owner,
                    channel,
                    thread.as_ref(),
                    *through,
                )? {
                    applied
                        .outcomes
                        .insert(ProjectionRef(index), DurableOutcome::Inbox(entry));
                }
            }
            DurableEffect::Direct(DurableDirectEffect::RetractionTombstone {
                archive,
                target,
                tombstone,
            }) => {
                MamArchiveRepository::replace_with_tombstone_in_write(
                    tx, archive, target, tombstone,
                )?;
                if observers_enabled {
                    RoomObservationRepository::retract_in_write(
                        tx,
                        archive,
                        target,
                        crate::time::now_ms(),
                    )?;
                }
            }
            DurableEffect::Direct(DurableDirectEffect::DmCallThreadProjection {
                owner,
                mutation,
            }) => InboxRepository::apply_call_thread_in_write(tx, key, owner, mutation)?,
        }
        completed.push(effect);
    }
    for receipt in completed_receipts(plan, &completed)? {
        EffectReceiptRepository::record_receipt_in_write(
            tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )?;
        note_receipt(&mut applied, receipt);
    }
    if let Some(publication) = publication {
        RoomObservationRepository::mark_published_in_write(
            tx,
            &publication.id,
            crate::time::now_ms(),
        )?;
    }
    Ok(applied)
}
fn corresponds(effect: &DurableEffect, intent: &IngressEffectIntent) -> bool {
    match (effect, intent) {
        (
            DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                archive, message, ..
            }),
            IngressEffectIntent::ArchiveAuthoritative {
                archive: stored,
                stanza_id,
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                archive: stored,
                stanza_id,
                ..
            },
        )
        | (
            DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
                room: archive,
                message,
                ..
            }),
            IngressEffectIntent::ArchiveAuthoritative {
                archive: stored,
                stanza_id,
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                archive: stored,
                stanza_id,
                ..
            },
        ) => archive == stored && message.id == stanza_id.id,
        (
            DurableEffect::Direct(DurableDirectEffect::ProjectInbox {
                owner,
                entry,
                increment_unread,
            }),
            IngressEffectIntent::InboxProject {
                owner: stored,
                mutation:
                    waddle_xmpp::ingress::InboxProjectionMutation::Direct {
                        entry: saved,
                        increment_unread: saved_unread,
                    },
            },
        ) => owner == stored && entry.as_ref() == saved && increment_unread == saved_unread,
        (
            DurableEffect::Direct(DurableDirectEffect::DmCallThreadProjection { owner, mutation }),
            IngressEffectIntent::InboxProject {
                owner: stored,
                mutation: saved,
            },
        ) => owner == stored && mutation.as_ref() == saved,
        (
            DurableEffect::Direct(DurableDirectEffect::MarkInboxRead {
                owner,
                channel,
                thread,
                ..
            }),
            IngressEffectIntent::InboxProject {
                owner: stored,
                mutation,
            },
        ) => {
            owner == stored
                && match mutation {
                    waddle_xmpp::ingress::InboxProjectionMutation::GroupchatChannelRead {
                        room,
                    } => room == channel && thread.is_none(),
                    waddle_xmpp::ingress::InboxProjectionMutation::GroupchatThreadRead {
                        room,
                        thread_id,
                    } => room == channel && thread.as_ref() == Some(thread_id),
                    waddle_xmpp::ingress::InboxProjectionMutation::DirectRead { peer } => {
                        peer == channel && thread.is_none()
                    }
                    _ => false,
                }
        }
        (
            DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox {
                owner,
                entry,
                is_recipient,
                ..
            }),
            IngressEffectIntent::InboxProject {
                owner: stored,
                mutation,
            },
        ) => {
            owner == stored
                && match mutation {
                    waddle_xmpp::ingress::InboxProjectionMutation::GroupchatChannel {
                        room,
                        increment_unread,
                    } => {
                        room == &entry.partner
                            && entry.thread_id.is_none()
                            && increment_unread == is_recipient
                    }
                    waddle_xmpp::ingress::InboxProjectionMutation::GroupchatThread {
                        room,
                        thread_id,
                    } => {
                        room == &entry.partner
                            && entry.thread_id.as_deref() == Some(thread_id.as_str())
                    }
                    waddle_xmpp::ingress::InboxProjectionMutation::GroupchatChannelAndThread {
                        room,
                        thread_id,
                        increment_unread,
                    } => {
                        room == &entry.partner
                            && increment_unread == is_recipient
                            && (entry.thread_id.is_none()
                                || entry.thread_id.as_deref() == Some(thread_id.as_str()))
                    }
                    _ => false,
                }
        }
        (
            DurableEffect::Direct(DurableDirectEffect::RetractionTombstone {
                archive, target, ..
            }),
            IngressEffectIntent::RetractionTombstone { mutation },
        ) => archive == &mutation.archive && target == &mutation.target_stanza_id,
        (
            DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox {
                recovery: Some(recovery),
                ..
            }),
            IngressEffectIntent::GroupchatNotificationRecovery { mutation },
        ) => {
            mutation.action == waddle_xmpp::ingress::GroupchatNotificationRecoveryAction::Recorded
                && mutation.recipient == recovery.key.recipient
                && mutation.room == recovery.key.room
                && mutation.thread_id.as_ref().map(|thread| thread.as_str())
                    == recovery.key.thread_id.as_deref()
                && mutation.archive_stanza_id == recovery.key.archive_stanza_id
                && mutation.sender == recovery.sender_jid
                && mutation.is_live_occupant == recovery.is_live_occupant
                && mutation.room_members_only == recovery.room_members_only
                && mutation.sender_can_broadcast_channel_mention
                    == recovery.sender_can_broadcast_channel_mention
                && mutation.created_at_ms == recovery.created_at_ms
        }
        _ => false,
    }
}

/// The recorded intents whose receipt proves the recovery was already settled.
fn settled_recovery_intents<'a>(
    recovery: &'a PlannedGroupchatNotificationRecovery,
    recorded: &'a [IngressEffectIntent],
) -> impl Iterator<Item = &'a IngressEffectIntent> {
    recorded.iter().filter(move |intent| {
        matches!(intent, IngressEffectIntent::GroupchatNotificationRecovery { mutation }
            if matches!(
                mutation.action,
                waddle_xmpp::ingress::GroupchatNotificationRecoveryAction::Completed
                    | waddle_xmpp::ingress::GroupchatNotificationRecoveryAction::DeferredPolicy
            ) && mutation.recipient == recovery.key.recipient
                && mutation.room == recovery.key.room
                && mutation.archive_stanza_id == recovery.key.archive_stanza_id
                && mutation.thread_id.as_ref().map(|id| id.as_str())
                    == recovery.key.thread_id.as_deref())
    })
}

pub(crate) async fn recovery_completed(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    recovery: &PlannedGroupchatNotificationRecovery,
    recorded: &[IngressEffectIntent],
) -> Result<bool, IngressUowError> {
    for intent in settled_recovery_intents(recovery, recorded) {
        let receipt = receipt_key(intent)?;
        if EffectReceiptRepository::contains(tx, key, receipt.kind, &receipt.semantic_identity_hash)
            .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`recovery_completed`] inside a synchronous write closure.
#[cfg(feature = "test-support")]
pub(crate) fn recovery_completed_in_write(
    tx: &mut crate::db::WriteTransaction<'_, '_>,
    key: MessageKey,
    recovery: &PlannedGroupchatNotificationRecovery,
    recorded: &[IngressEffectIntent],
) -> Result<bool, IngressUowError> {
    for intent in settled_recovery_intents(recovery, recorded) {
        let receipt = receipt_key(intent)?;
        if EffectReceiptRepository::contains_in_write(
            tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn durable_intent_complete(completed: &[&DurableEffect], intent: &IngressEffectIntent) -> bool {
    let matching = completed
        .iter()
        .copied()
        .filter(|effect| corresponds(effect, intent))
        .collect::<Vec<_>>();
    if matches!(
        intent,
        IngressEffectIntent::InboxProject {
            mutation: waddle_xmpp::ingress::InboxProjectionMutation::GroupchatChannelAndThread { .. },
            ..
        }
    ) {
        let channel = matching.iter().any(|effect| matches!(effect, DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox { entry, .. }) if entry.thread_id.is_none()));
        let thread = matching.iter().any(|effect| matches!(effect, DurableEffect::Room(DurableRoomEffect::ProjectGroupchatInbox { entry, .. }) if entry.thread_id.is_some()));
        channel && thread
    } else {
        !matching.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use jid::BareJid;
    #[test]
    fn inbox_receipt_requires_the_applied_projection_payload() {
        let owner: BareJid = "owner@example.test".parse().expect("owner");
        let peer: BareJid = "peer@example.test".parse().expect("peer");
        let entry = waddle_xmpp::inbox::InboxEntry::new(
            peer,
            waddle_xmpp::inbox::ConversationKind::Direct,
            "id",
            1,
        );
        let effect = DurableEffect::Direct(DurableDirectEffect::ProjectInbox {
            owner: owner.clone(),
            entry: Box::new(entry.clone()),
            increment_unread: true,
        });
        let mut intent = IngressEffectIntent::InboxProject {
            owner,
            mutation: waddle_xmpp::ingress::InboxProjectionMutation::Direct {
                entry,
                increment_unread: true,
            },
        };
        assert!(corresponds(&effect, &intent));
        if let IngressEffectIntent::InboxProject {
            mutation:
                waddle_xmpp::ingress::InboxProjectionMutation::Direct {
                    increment_unread, ..
                },
            ..
        } = &mut intent
        {
            *increment_unread = false;
        }
        assert!(!corresponds(&effect, &intent));
    }
}
