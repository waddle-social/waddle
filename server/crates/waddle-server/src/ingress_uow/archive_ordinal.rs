//! Finalize derived archive authority under the canonical message lock.
use sha2::{Digest, Sha256};
use waddle_xmpp::ingress::{IngressEffectIntent, IngressEffectKey, MessageKey};
use waddle_xmpp::mam::ArchiveOrdinal;

#[cfg(any(test, feature = "test-support"))]
use super::IngressUowTransaction;
use super::{EffectIntentRepository, IngressUowError};
use crate::db::WriteTransaction;

/// A planned archive intent whose ordinal is still unfinalized (`None`) matches
/// the recorded intent that carries the committed ordinal: the position is
/// derived state, never identity, so it cannot make two otherwise identical
/// authorities contradict.
pub(super) fn archive_intent_matches(
    recorded: &IngressEffectIntent,
    planned: &IngressEffectIntent,
) -> bool {
    if recorded == planned {
        return true;
    }
    let recorded_ordinal = match recorded {
        IngressEffectIntent::ArchiveAuthoritative { ordinal, .. }
        | IngressEffectIntent::SystemMessageArchive { ordinal, .. } => *ordinal,
        _ => return false,
    };
    let mut planned = planned.clone();
    match &mut planned {
        IngressEffectIntent::ArchiveAuthoritative { ordinal, .. }
        | IngressEffectIntent::SystemMessageArchive { ordinal, .. }
            if ordinal.is_none() =>
        {
            *ordinal = recorded_ordinal;
        }
        _ => return false,
    }
    *recorded == planned
}

const RECORD_ARCHIVE_ORDINAL_SQL: &str = "UPDATE ingress_effect_intents SET payload = ? WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND payload_version = 1";

/// The encoded intent that carries a newly recorded position.
struct OrdinalUpdate {
    kind: i32,
    payload: Vec<u8>,
    hash: [u8; 32],
}

fn require_archive_key(key: &IngressEffectKey) -> Result<(), IngressUowError> {
    if !matches!(key, IngressEffectKey::ArchiveAuthoritative(..)) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}

/// The update that records `ordinal` on the intent `key` among `recorded`, or
/// `None` when the intent already carries that position.
fn ordinal_update(
    recorded: Vec<IngressEffectIntent>,
    key: &IngressEffectKey,
    ordinal: ArchiveOrdinal,
) -> Result<Option<OrdinalUpdate>, IngressUowError> {
    let mut intent = recorded
        .into_iter()
        .find(|intent| intent.semantic_key() == *key)
        .ok_or(IngressUowError::EffectIntentConflict)?;
    let (IngressEffectIntent::ArchiveAuthoritative {
        ordinal: recorded, ..
    }
    | IngressEffectIntent::SystemMessageArchive {
        ordinal: recorded, ..
    }) = &mut intent
    else {
        return Err(IngressUowError::EffectIntentConflict);
    };
    if let Some(recorded) = *recorded {
        if recorded != ordinal {
            return Err(IngressUowError::ArchiveOrdinalConflict {
                recorded,
                stored: ordinal,
            });
        }
        return Ok(None);
    }
    *recorded = Some(ordinal);
    let hash: [u8; 32] = Sha256::digest(key.storage_identity().as_bytes()).into();
    let (kind, payload) = intent.with_encoded_v1(|kind, payload| (kind, payload.to_vec()))?;
    Ok(Some(OrdinalUpdate {
        kind,
        payload,
        hash,
    }))
}

fn ordinal_update_params(message_key: MessageKey, update: OrdinalUpdate) -> Vec<crate::db::Value> {
    crate::db_params![
        update.payload,
        message_key.to_storage().to_string(),
        i64::from(update.kind),
        update.hash.to_vec()
    ]
}

fn require_one_row(changed: u64) -> Result<(), IngressUowError> {
    if changed != 1 {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}

impl EffectIntentRepository {
    /// Persist the committed position without changing the effect's identity or version.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn record_archive_ordinal(
        tx: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        key: &IngressEffectKey,
        ordinal: ArchiveOrdinal,
    ) -> Result<(), IngressUowError> {
        require_archive_key(key)?;
        let recorded = Self::load(tx, message_key).await?;
        let Some(update) = ordinal_update(recorded, key, ordinal)? else {
            return Ok(());
        };
        let changed = tx
            .transaction_mut()
            .execute(
                RECORD_ARCHIVE_ORDINAL_SQL,
                ordinal_update_params(message_key, update),
            )
            .await?;
        require_one_row(changed)
    }

    /// [`Self::record_archive_ordinal`] inside a synchronous write closure.
    pub(crate) fn record_archive_ordinal_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        key: &IngressEffectKey,
        ordinal: ArchiveOrdinal,
    ) -> Result<(), IngressUowError> {
        require_archive_key(key)?;
        let recorded = Self::load_in_write(tx, message_key)?;
        let Some(update) = ordinal_update(recorded, key, ordinal)? else {
            return Ok(());
        };
        let changed = tx.execute(
            RECORD_ARCHIVE_ORDINAL_SQL,
            ordinal_update_params(message_key, update),
        )?;
        require_one_row(changed)
    }
}
