//! Restore and finalize the derived archive position under canonical authority.
use crate::db::WriteTransaction;
use crate::ingress_uow::{EffectIntentRepository, IngressUowError, IngressUowTransaction};
use jid::BareJid;
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};
use waddle_xmpp::mam::{ArchiveExpectation, ArchiveOrdinal, ArchivedMessage, MamTxStoreOutcome};

pub(super) fn restore(
    planned: &mut [IngressEffectIntent],
    recorded: &[IngressEffectIntent],
) -> Result<(), IngressUowError> {
    for (index, intent) in recorded.iter().enumerate() {
        for other in &recorded[index + 1..] {
            if intent.semantic_key() == other.semantic_key() {
                check_ordinals(intent, other)?;
            }
        }
    }
    for intent in planned {
        let authority = intent.authority_key();
        let Some(saved) = recorded.iter().find(|row| row.authority_key() == authority) else {
            continue;
        };
        check_ordinals(intent, saved)?;
        if let (
            IngressEffectIntent::ArchiveAuthoritative {
                archived_at,
                ordinal,
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                archived_at,
                ordinal,
                ..
            },
            IngressEffectIntent::ArchiveAuthoritative {
                archived_at: saved_at,
                ordinal: saved_ordinal,
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                archived_at: saved_at,
                ordinal: saved_ordinal,
                ..
            },
        ) = (intent, saved)
        {
            *archived_at = *saved_at;
            *ordinal = *saved_ordinal;
        }
    }
    Ok(())
}

fn check_ordinals(
    intent: &IngressEffectIntent,
    saved: &IngressEffectIntent,
) -> Result<(), IngressUowError> {
    match (intent, saved) {
        (
            IngressEffectIntent::ArchiveAuthoritative {
                ordinal: Some(stored),
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                ordinal: Some(stored),
                ..
            },
            IngressEffectIntent::ArchiveAuthoritative {
                ordinal: Some(recorded),
                ..
            }
            | IngressEffectIntent::SystemMessageArchive {
                ordinal: Some(recorded),
                ..
            },
        ) if stored != recorded => Err(IngressUowError::ArchiveOrdinalConflict {
            recorded: *recorded,
            stored: *stored,
        }),
        _ => Ok(()),
    }
}

pub(super) fn expectation(
    key: MessageKey,
    recorded: &[IngressEffectIntent],
    archive: &BareJid,
    message: &ArchivedMessage,
) -> ArchiveExpectation {
    recorded.iter().find_map(|intent| match intent {
        IngressEffectIntent::ArchiveAuthoritative { archive: saved, stanza_id, archived_at, ordinal, .. }
        | IngressEffectIntent::SystemMessageArchive { archive: saved, stanza_id, archived_at, ordinal, .. }
            if saved == archive && stanza_id.id == message.id => {
                if ordinal.is_none() {
                    tracing::warn!(message_key = ?key, %archive, "recorded archive authority has no ordinal; missing-row repair allocates a position");
                }
                Some(ArchiveExpectation::Existing {
                    stanza_id: stanza_id.clone(),
                    archived_at: *archived_at,
                    ordinal: *ordinal,
                })
            }
        _ => None,
    }).unwrap_or(ArchiveExpectation::Fresh)
}

pub(super) async fn finalize(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    intents: &[IngressEffectIntent],
    archive: &BareJid,
    message: &ArchivedMessage,
    outcome: &MamTxStoreOutcome,
) -> Result<(), IngressUowError> {
    let Some(ordinal) = stored_ordinal(outcome) else {
        return Ok(());
    };
    for intent in archive_authorities(intents, archive, message) {
        EffectIntentRepository::record_archive_ordinal(tx, key, &intent.semantic_key(), ordinal)
            .await?;
    }
    super::archive_dispatch::record(tx, key, archive, message, ordinal, intents).await
}

/// [`finalize`] inside a synchronous write closure.
pub(super) fn finalize_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    intents: &[IngressEffectIntent],
    archive: &BareJid,
    message: &ArchivedMessage,
    outcome: &MamTxStoreOutcome,
) -> Result<(), IngressUowError> {
    let Some(ordinal) = stored_ordinal(outcome) else {
        return Ok(());
    };
    for intent in archive_authorities(intents, archive, message) {
        EffectIntentRepository::record_archive_ordinal_in_write(
            tx,
            key,
            &intent.semantic_key(),
            ordinal,
        )?;
    }
    super::archive_dispatch::record_in_write(tx, key, archive, message, ordinal, intents)
}

/// The position a store left the message at; none for a tombstone or an
/// expired archive.
fn stored_ordinal(outcome: &MamTxStoreOutcome) -> Option<ArchiveOrdinal> {
    match outcome {
        MamTxStoreOutcome::Inserted { ordinal, .. }
        | MamTxStoreOutcome::Existing { ordinal, .. }
        | MamTxStoreOutcome::Repaired { ordinal, .. } => Some(*ordinal),
        MamTxStoreOutcome::TombstoneHit(_) | MamTxStoreOutcome::Expired(_) => None,
    }
}

/// The recorded archive authorities for this message in this archive.
fn archive_authorities<'a>(
    intents: &'a [IngressEffectIntent],
    archive: &'a BareJid,
    message: &'a ArchivedMessage,
) -> impl Iterator<Item = &'a IngressEffectIntent> {
    intents.iter().filter(move |intent| {
        matches!(intent,
            IngressEffectIntent::ArchiveAuthoritative { archive: saved, stanza_id, .. }
            | IngressEffectIntent::SystemMessageArchive { archive: saved, stanza_id, .. }
            if saved == archive && stanza_id.id == message.id
        )
    })
}

#[cfg(test)]
mod tests;
