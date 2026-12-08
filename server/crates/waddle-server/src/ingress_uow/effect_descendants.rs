//! Foundation references for scheduled descendants, never completion receipts.

use crate::db::DatabaseError;
use crate::ingress_substrate::IngressSubstrateError;
use crate::ingress_substrate::MessageWriteOutcome;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use waddle_xmpp::ingress::{DeliveryKey, IngressEffectKey, MessageKey, ProtocolEpoch};

use super::{IngressUowError, IngressUowTransaction};
use crate::db::{Database, Transaction, WriteTransaction};
use crate::ingress_substrate::EnteredTransaction;
use crate::ingress_substrate::{
    acquire_epoch_lock_first, acquire_epoch_lock_first_in_write, supported_protocol_epoch,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct EffectDescendantRepository;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectDeliveryBinding {
    Bound(DeliveryKey),
    AwaitingDurableOwner,
}

/// Begin a raw scheduler writer. Stores that schedule ingress descendants may
/// run standalone, so the handle needs no ingress foundation.
#[track_caller]
pub(crate) fn begin_raw_ingress_writer(
    db: &Database,
) -> impl std::future::Future<Output = Result<EnteredTransaction<'_>, IngressUowError>> + '_ {
    let site = waddle_db::TxSite::caller();
    async move { Ok(crate::ingress_substrate::begin_unattested_raw_writer_at(site, db).await?) }
}

impl EffectDescendantRepository {
    pub async fn lock_nowait(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::lock_nowait_on(tx, message_key).await
    }

    pub async fn lock_all_nowait(
        transaction: &mut IngressUowTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::lock_all_nowait_on(tx, descendant).await
    }

    pub async fn copy(
        transaction: &mut IngressUowTransaction<'_>,
        source: Uuid,
        target: Uuid,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::copy_on(tx, source, target).await
    }

    pub async fn settle_all(
        transaction: &mut IngressUowTransaction<'_>,
        descendant: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::settle_all_on(tx, descendant, now).await
    }

    /// New parents acquired after pre-existing work must never wait: abort the
    /// whole UoW so its complete lock set can be retried from the beginning.
    async fn lock_nowait_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        install_epoch_proof(tx).await?;
        let mut rows = tx
            .query(
                LOCK_NOWAIT_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .await
            .map_err(canonical_nowait_error)?;
        if rows.next().await.map_err(canonical_nowait_error)?.is_none() {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(())
    }

    async fn lock_all_nowait_on(
        tx: &mut EnteredTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        if !table_exists(tx).await? {
            return Ok(());
        }
        install_epoch_proof(tx).await?;
        for key in ancestor_keys(tx, descendant).await? {
            Self::lock_nowait_on(tx, key).await?;
        }
        Ok(())
    }
    /// Take Foundation locks before scheduler/config/source row locks.
    async fn lock_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        Self::lock_nowait_on(tx, message_key).await
    }

    pub async fn bind_effect(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<EffectDeliveryBinding, IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::bind_effect_on(tx, message_key, effect).await
    }

    async fn bind_effect_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<EffectDeliveryBinding, IngressUowError> {
        Self::lock_on(tx, message_key).await?;
        ensure_intent(tx, message_key, effect).await?;
        if awaits_durable_owner(effect) {
            return Ok(EffectDeliveryBinding::AwaitingDurableOwner);
        }
        let key = DeliveryKey::effect(message_key, effect);
        let outcome = crate::ingress_substrate::record_delivery(tx, key, message_key).await?;
        bound_delivery(key, outcome)
    }

    /// [`Self::bind_effect`] inside a synchronous write closure: the same
    /// statements in the same order, with the same refusals.
    pub(crate) fn bind_effect_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<EffectDeliveryBinding, IngressUowError> {
        install_epoch_proof_in_write(tx)?;
        let locked = tx
            .query_one(
                LOCK_NOWAIT_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .map_err(canonical_nowait_error)?;
        if locked.is_none() {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        if tx
            .query_one(ENSURE_INTENT_SQL, intent_params(message_key, effect))?
            .is_none()
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        if awaits_durable_owner(effect) {
            return Ok(EffectDeliveryBinding::AwaitingDurableOwner);
        }
        let key = DeliveryKey::effect(message_key, effect);
        let outcome = crate::ingress_substrate::record_delivery_in_write(tx, key, message_key)?;
        bound_delivery(key, outcome)
    }

    pub async fn attach(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::attach_on(tx, message_key, effect, descendant).await
    }

    /// Bind scheduling custody to one recorded canonical effect and its target.
    async fn attach_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        if Self::bind_effect_on(tx, message_key, effect).await?
            == EffectDeliveryBinding::AwaitingDurableOwner
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let query = "INSERT INTO ingress_effect_descendants (message_key, kind, semantic_identity_hash, descendant_key) VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING";
        let inserted = tx
            .execute(
                query,
                crate::db_params![
                    message_key.to_storage().to_string(),
                    effect.storage_kind(),
                    identity_hash(effect).to_vec(),
                    descendant.to_string()
                ],
            )
            .await?;
        if inserted > 0 {
            crate::ingress_substrate::invalidate_retention(tx, message_key).await?;
        }
        Ok(())
    }

    /// Lock all ancestors in canonical order before touching a scheduler row.
    async fn lock_all_on(
        tx: &mut EnteredTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        if !table_exists(tx).await? {
            return Ok(());
        }
        install_epoch_proof(tx).await?;
        for key in ancestor_keys(tx, descendant).await? {
            Self::lock_on(tx, key).await?;
        }
        Ok(())
    }

    /// Copy ancestry during candidate fanout/coalescing; the source stays live
    /// until its caller has copied every target and explicitly settles it.
    async fn copy_on(
        tx: &mut EnteredTransaction<'_>,
        source: Uuid,
        target: Uuid,
    ) -> Result<(), IngressUowError> {
        if !table_exists(tx).await? {
            return Ok(());
        }
        Self::lock_all_nowait_on(tx, source).await?;
        let keys = ancestor_keys(tx, source).await?;
        tx.execute(
            "INSERT INTO ingress_effect_descendants (message_key, kind, semantic_identity_hash, descendant_key) SELECT message_key, kind, semantic_identity_hash, ? FROM ingress_effect_descendants WHERE descendant_key = ? AND settled_at IS NULL ON CONFLICT DO NOTHING",
            crate::db_params![target.to_string(), source.to_string()],
        ).await?;
        for key in keys {
            crate::ingress_substrate::invalidate_retention(tx, key).await?;
        }
        Ok(())
    }

    /// Explicit durable scheduler/provider settlement, not transport ACK.
    async fn settle_all_on(
        tx: &mut EnteredTransaction<'_>,
        descendant: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), IngressUowError> {
        if !table_exists(tx).await? {
            return Ok(());
        }
        Self::lock_all_on(tx, descendant).await?;
        let keys = ancestor_keys(tx, descendant).await?;
        let query = "UPDATE ingress_effect_descendants SET settled_at = ? WHERE descendant_key = ? AND settled_at IS NULL";
        tx.execute(
            query,
            crate::db_params![now.to_rfc3339(), descendant.to_string()],
        )
        .await?;
        for key in keys {
            crate::ingress_substrate::refresh_retention(tx, key, now).await?;
        }
        Ok(())
    }
}

/// The descendant repository as scheduler stores use it, on their own
/// unqualified statements. Each method requires an [`EnteredTransaction`],
/// which [`begin_raw_ingress_writer`] returns and an ingress unit-of-work
/// transaction lends, so a descendant lock or write cannot be issued on a
/// transaction that was opened directly on a database handle.
impl EffectDescendantRepository {
    /// Take Foundation locks before scheduler/config/source row locks.
    pub(crate) async fn lock_raw(
        writer: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        Self::lock_on(writer, message_key).await
    }

    /// Lock every ancestor without waiting; a held parent aborts the caller.
    pub(crate) async fn lock_all_nowait_raw(
        writer: &mut EnteredTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        Self::lock_all_nowait_on(writer, descendant).await
    }

    /// Lock all ancestors in canonical order before touching a scheduler row.
    pub(crate) async fn lock_all_raw(
        writer: &mut EnteredTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        Self::lock_all_on(writer, descendant).await
    }

    /// Bind scheduling custody to one recorded canonical effect and its target.
    pub(crate) async fn attach_raw(
        writer: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        Self::attach_on(writer, message_key, effect, descendant).await
    }

    /// Copy ancestry during candidate fanout/coalescing; the source stays live
    /// until its caller has copied every target and explicitly settles it.
    pub(crate) async fn copy_raw(
        writer: &mut EnteredTransaction<'_>,
        source: Uuid,
        target: Uuid,
    ) -> Result<(), IngressUowError> {
        Self::copy_on(writer, source, target).await
    }

    /// Explicit durable scheduler/provider settlement, not transport ACK.
    pub(crate) async fn settle_all_raw(
        writer: &mut EnteredTransaction<'_>,
        descendant: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), IngressUowError> {
        Self::settle_all_on(writer, descendant, now).await
    }
}

async fn ensure_intent(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    effect: &IngressEffectKey,
) -> Result<(), IngressUowError> {
    ensure_intent_in_prepared(tx, message_key, effect).await
}

fn identity_hash(effect: &IngressEffectKey) -> [u8; 32] {
    Sha256::digest(effect.storage_identity().as_bytes()).into()
}

async fn install_epoch_proof(tx: &mut Transaction<'_>) -> Result<(), IngressUowError> {
    bound_raw_transaction(tx).await?;
    let live = acquire_epoch_lock_first(tx).await?;
    require_supported_epoch(live)
}

/// [`install_epoch_proof`] inside a synchronous write closure. SQLite has no
/// per-transaction timeouts to tighten, so the epoch lock is the only step.
fn install_epoch_proof_in_write(tx: &mut WriteTransaction<'_, '_>) -> Result<(), IngressUowError> {
    let live = acquire_epoch_lock_first_in_write(tx)?;
    require_supported_epoch(live)
}

fn require_supported_epoch(live: ProtocolEpoch) -> Result<(), IngressUowError> {
    let supported = supported_protocol_epoch();
    if live > supported {
        return Err(IngressUowError::EpochUnsupported { live, supported });
    }
    Ok(())
}

async fn table_exists(tx: &mut Transaction<'_>) -> Result<bool, IngressUowError> {
    bound_raw_transaction(tx).await?;
    descendant_foundation_exists(tx).await
}

async fn descendant_foundation_exists(tx: &mut Transaction<'_>) -> Result<bool, IngressUowError> {
    let query =
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ingress_effect_descendants'";
    let mut rows = tx.query(query, ()).await?;
    Ok(rows.next().await?.is_some())
}

/// Bound epoch and catalog waits, retaining any tighter transaction bounds.
pub(crate) async fn bound_raw_transaction(tx: &mut Transaction<'_>) -> Result<(), IngressUowError> {
    if !crate::ingress_substrate::tighten_local_transaction_timeouts(tx).await? {
        return Err(IngressUowError::TransactionBoundsUnproven);
    }
    Ok(())
}

async fn ancestor_keys(
    tx: &mut EnteredTransaction<'_>,
    descendant: Uuid,
) -> Result<Vec<MessageKey>, IngressUowError> {
    ancestor_keys_in_prepared(tx, descendant).await
}

pub(crate) fn canonical_nowait_error(error: DatabaseError) -> IngressUowError {
    error.into()
}

async fn ancestor_keys_in_prepared(
    tx: &mut EnteredTransaction<'_>,
    descendant: Uuid,
) -> Result<Vec<MessageKey>, IngressUowError> {
    let query = "SELECT DISTINCT message_key FROM ingress_effect_descendants WHERE descendant_key = ? AND settled_at IS NULL ORDER BY message_key";
    let mut rows = tx
        .query(query, crate::db_params![descendant.to_string()])
        .await?;
    let mut keys = Vec::new();
    while let Some(row) = rows.next().await? {
        let value: String = row.get(0)?;
        keys.push(MessageKey::from_storage(
            value
                .parse()
                .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey)?,
        ));
    }
    Ok(keys)
}

async fn ensure_intent_in_prepared(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    effect: &IngressEffectKey,
) -> Result<(), IngressUowError> {
    let mut rows = tx
        .query(ENSURE_INTENT_SQL, intent_params(message_key, effect))
        .await?;
    if rows.next().await?.is_none() {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}

const LOCK_NOWAIT_SQL: &str = "SELECT 1 FROM ingress_messages WHERE message_key = ?";

const ENSURE_INTENT_SQL: &str = "SELECT 1 FROM ingress_effect_intents WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ?";

fn intent_params(message_key: MessageKey, effect: &IngressEffectKey) -> Vec<crate::db::Value> {
    crate::db_params![
        message_key.to_storage().to_string(),
        effect.storage_kind(),
        identity_hash(effect).to_vec()
    ]
}

/// Effects whose durable owner records the delivery, not this binding.
fn awaits_durable_owner(effect: &IngressEffectKey) -> bool {
    matches!(
        effect,
        IngressEffectKey::CallSignal(..)
            | IngressEffectKey::Pin(..)
            | IngressEffectKey::DmPinMutation(..)
            | IngressEffectKey::DmCallThreadState(..)
    )
}

fn bound_delivery(
    key: DeliveryKey,
    outcome: MessageWriteOutcome,
) -> Result<EffectDeliveryBinding, IngressUowError> {
    if outcome == MessageWriteOutcome::MessageVanished {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    Ok(EffectDeliveryBinding::Bound(key))
}
