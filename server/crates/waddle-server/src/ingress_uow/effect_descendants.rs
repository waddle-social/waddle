//! Foundation references for scheduled descendants, never completion receipts.

use crate::db::DatabaseError;
use crate::ingress_substrate::IngressSubstrateError;
use crate::ingress_substrate::MessageWriteOutcome;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use waddle_xmpp::ingress::{DeliveryKey, IngressEffectKey, MessageKey};

use super::{IngressUowError, IngressUowTransaction};
use crate::db::{Database, IntoParams, Transaction};
use crate::ingress_substrate::DefinerApiCandidateContext;
use crate::ingress_substrate::{
    acquire_epoch_lock_first, prepared_ingress_sql, supported_protocol_epoch,
    PreparedAttestedReceiptWriter, PreparedIngressRelation,
};
use crate::ingress_substrate::{begin_unattested_raw_writer, EnteredTransaction};

#[derive(Debug, Default, Clone, Copy)]
pub struct EffectDescendantRepository;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectDeliveryBinding {
    Bound(DeliveryKey),
    AwaitingDurableOwner,
}

/// Begin a raw scheduler writer. Stores that schedule ingress descendants may
/// run standalone, so the handle needs no ingress foundation.
pub(crate) async fn begin_raw_ingress_writer(
    db: &Database,
) -> Result<EnteredTransaction<'_>, IngressUowError> {
    Ok(begin_unattested_raw_writer(db).await?)
}

impl EffectDescendantRepository {
    pub async fn lock_nowait(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        let (tx, _prepared) = transaction.prepared_parts();
        Self::lock_nowait_on(tx, message_key).await
    }

    pub async fn lock_all_nowait(
        transaction: &mut IngressUowTransaction<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        let (tx, _prepared) = transaction.prepared_parts();
        Self::lock_all_nowait_on(tx, descendant).await
    }

    pub async fn copy(
        transaction: &mut IngressUowTransaction<'_>,
        source: Uuid,
        target: Uuid,
    ) -> Result<(), IngressUowError> {
        let (tx, _prepared) = transaction.prepared_parts();
        Self::copy_on(tx, source, target).await
    }

    pub async fn settle_all(
        transaction: &mut IngressUowTransaction<'_>,
        descendant: Uuid,
        now: DateTime<Utc>,
    ) -> Result<(), IngressUowError> {
        let (tx, _prepared) = transaction.prepared_parts();
        Self::settle_all_on(tx, descendant, now).await
    }

    /// Fixed API variants for raw callers that retain the same prepared
    /// relation-guard transaction. These never begin or commit transactions.
    pub(crate) async fn lock_message_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid)",
            api.qualified_function("waddle_ingress_lock_message_nowait"),
        );
        let mut rows = tx
            .query(
                &query,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .await
            .map_err(canonical_nowait_error)?;
        let row = rows
            .next()
            .await
            .map_err(canonical_nowait_error)?
            .ok_or(IngressSubstrateError::InvalidDefinerApiResult)?;
        let locked: bool = row.get(0).map_err(canonical_nowait_error)?;
        if rows.next().await.map_err(canonical_nowait_error)?.is_some() {
            return Err(IngressSubstrateError::InvalidDefinerApiResult.into());
        }
        if !locked {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(())
    }

    pub(crate) async fn lock_all_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid)",
            api.qualified_function("waddle_ingress_lock_descendant_ancestors_nowait"),
        );
        let mut rows = tx
            .query(&query, crate::db_params![descendant.to_string()])
            .await
            .map_err(canonical_nowait_error)?;
        let row = rows
            .next()
            .await
            .map_err(canonical_nowait_error)?
            .ok_or(IngressSubstrateError::InvalidDefinerApiResult)?;
        let locked: bool = row.get(0).map_err(canonical_nowait_error)?;
        if rows.next().await.map_err(canonical_nowait_error)?.is_some() {
            return Err(IngressSubstrateError::InvalidDefinerApiResult.into());
        }
        if !locked {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(())
    }

    pub(crate) async fn attach_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
        kind: i32,
        semantic_identity_hash: &[u8],
        descendant: Uuid,
    ) -> Result<bool, IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid, ?::integer, ?::bytea, ?::uuid)",
            api.qualified_function("waddle_ingress_attach_descendant"),
        );
        candidate_boolean(
            tx,
            &query,
            crate::db_params![
                message_key.to_storage().to_string(),
                kind,
                semantic_identity_hash.to_vec(),
                descendant.to_string()
            ],
        )
        .await
    }

    pub(crate) async fn copy_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        source: Uuid,
        target: Uuid,
    ) -> Result<(), IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid, ?::uuid)",
            api.qualified_function("waddle_ingress_copy_descendant"),
        );
        let copied = candidate_boolean(
            tx,
            &query,
            crate::db_params![source.to_string(), target.to_string()],
        )
        .await?;
        if copied {
            Ok(())
        } else {
            Err(IngressSubstrateError::InvalidDefinerApiResult.into())
        }
    }

    pub(crate) async fn settle_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        descendant: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<(), IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid)",
            api.qualified_function("waddle_ingress_settle_descendant"),
        );
        let settled =
            candidate_boolean(tx, &query, crate::db_params![descendant.to_string()]).await?;
        if settled {
            Ok(())
        } else {
            Err(IngressSubstrateError::InvalidDefinerApiResult.into())
        }
    }

    pub(crate) async fn bind_effect_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<EffectDeliveryBinding, IngressUowError> {
        Self::lock_message_with_candidate_api(tx, api, message_key).await?;
        ensure_intent_with_candidate_api(tx, api, message_key, effect).await?;
        if matches!(
            effect,
            IngressEffectKey::CallSignal(..)
                | IngressEffectKey::Pin(..)
                | IngressEffectKey::DmPinMutation(..)
                | IngressEffectKey::DmCallThreadState(..)
        ) {
            return Ok(EffectDeliveryBinding::AwaitingDurableOwner);
        }
        let key = DeliveryKey::effect(message_key, effect);
        let outcome = crate::ingress_substrate::record_delivery_in_prepared_transaction(
            tx,
            Some(api.prepared()),
            key,
            message_key,
        )
        .await?;
        if outcome == MessageWriteOutcome::MessageVanished {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(EffectDeliveryBinding::Bound(key))
    }

    pub(crate) async fn attach_effect_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        if Self::bind_effect_with_candidate_api(tx, api, message_key, effect).await?
            == EffectDeliveryBinding::AwaitingDurableOwner
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        Self::attach_with_candidate_api(
            tx,
            api,
            message_key,
            effect.storage_kind(),
            &identity_hash(effect),
            descendant,
        )
        .await?;
        Ok(())
    }

    #[expect(
        dead_code,
        reason = "the restricted definer API candidate is not selected by production ingress yet"
    )]
    pub(crate) async fn descendant_exists_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        descendant_key: &str,
        pending_only: bool,
    ) -> Result<bool, IngressUowError> {
        let query = format!(
            "SELECT {}(?::text, ?::boolean)",
            api.qualified_function("waddle_ingress_descendant_exists"),
        );
        candidate_boolean(tx, &query, crate::db_params![descendant_key, pending_only]).await
    }

    pub(crate) async fn intent_exists_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<bool, IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid, ?::integer, ?::bytea)",
            api.qualified_function("waddle_ingress_intent_exists"),
        );
        candidate_boolean(
            tx,
            &query,
            crate::db_params![
                message_key.to_storage().to_string(),
                effect.storage_kind(),
                identity_hash(effect).to_vec()
            ],
        )
        .await
    }

    #[expect(
        dead_code,
        reason = "the restricted definer API candidate is not selected by production ingress yet"
    )]
    pub(crate) async fn descendant_settled_with_candidate_api(
        tx: &mut EnteredTransaction<'_>,
        api: &DefinerApiCandidateContext<'_>,
        message_key: MessageKey,
        kind: i32,
        semantic_identity_hash: &[u8],
        descendant_key: &str,
    ) -> Result<bool, IngressUowError> {
        let query = format!(
            "SELECT {}(?::uuid, ?::integer, ?::bytea, ?::text)",
            api.qualified_function("waddle_ingress_descendant_settled"),
        );
        candidate_boolean(
            tx,
            &query,
            crate::db_params![
                message_key.to_storage().to_string(),
                kind,
                semantic_identity_hash.to_vec(),
                descendant_key
            ],
        )
        .await
    }

    /// New parents acquired after pre-existing work must never wait: abort the
    /// whole UoW so its complete lock set can be retried from the beginning.
    async fn lock_nowait_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        install_epoch_proof(tx).await?;
        let query = "SELECT 1 FROM ingress_messages WHERE message_key = ?";
        let mut rows = tx
            .query(
                query,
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
        let (tx, _prepared) = transaction.prepared_parts();
        Self::bind_effect_on(tx, message_key, effect).await
    }

    async fn bind_effect_on(
        tx: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<EffectDeliveryBinding, IngressUowError> {
        Self::lock_on(tx, message_key).await?;
        ensure_intent(tx, message_key, effect).await?;
        if matches!(
            effect,
            IngressEffectKey::CallSignal(..)
                | IngressEffectKey::Pin(..)
                | IngressEffectKey::DmPinMutation(..)
                | IngressEffectKey::DmCallThreadState(..)
        ) {
            return Ok(EffectDeliveryBinding::AwaitingDurableOwner);
        }
        let key = DeliveryKey::effect(message_key, effect);
        let outcome = crate::ingress_substrate::record_delivery(tx, key, message_key).await?;
        if outcome == MessageWriteOutcome::MessageVanished {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(EffectDeliveryBinding::Bound(key))
    }

    pub async fn attach(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
        descendant: Uuid,
    ) -> Result<(), IngressUowError> {
        let (tx, _prepared) = transaction.prepared_parts();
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
    ensure_intent_in_prepared(tx, None, message_key, effect).await
}

fn identity_hash(effect: &IngressEffectKey) -> [u8; 32] {
    Sha256::digest(effect.storage_identity().as_bytes()).into()
}

async fn install_epoch_proof(tx: &mut Transaction<'_>) -> Result<(), IngressUowError> {
    bound_raw_transaction(tx).await?;
    let live = acquire_epoch_lock_first(tx).await?;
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
    ancestor_keys_in_prepared(tx, None, descendant).await
}

async fn candidate_boolean(
    tx: &mut EnteredTransaction<'_>,
    query: &str,
    params: impl IntoParams,
) -> Result<bool, IngressUowError> {
    let mut rows = tx.query(query, params).await?;
    let row = rows
        .next()
        .await?
        .ok_or(IngressSubstrateError::InvalidDefinerApiResult)?;
    let result: bool = row.get(0)?;
    if rows.next().await?.is_some() {
        return Err(IngressSubstrateError::InvalidDefinerApiResult.into());
    }
    Ok(result)
}

async fn ensure_intent_with_candidate_api(
    tx: &mut EnteredTransaction<'_>,
    api: &DefinerApiCandidateContext<'_>,
    message_key: MessageKey,
    effect: &IngressEffectKey,
) -> Result<(), IngressUowError> {
    if EffectDescendantRepository::intent_exists_with_candidate_api(tx, api, message_key, effect)
        .await?
    {
        Ok(())
    } else {
        Err(IngressUowError::EffectIntentConflict)
    }
}

pub(crate) fn canonical_nowait_error(error: DatabaseError) -> IngressUowError {
    if let crate::db::DatabaseError::Internal(sqlx::Error::Database(database)) = &error {
        if database.code().as_deref() == Some("55P03") {
            return IngressUowError::Database {
                retry_class: super::DbRetryClass::CanonicalLockContention,
                cause: None,
            };
        }
    }
    error.into()
}

async fn ancestor_keys_in_prepared(
    tx: &mut EnteredTransaction<'_>,
    prepared: Option<&PreparedAttestedReceiptWriter>,
    descendant: Uuid,
) -> Result<Vec<MessageKey>, IngressUowError> {
    let query = prepared_ingress_sql(
        tx.driver(),
        prepared,
        PreparedIngressRelation::EffectDescendants,
        (
            "SELECT DISTINCT message_key::text FROM ",
            " WHERE descendant_key = ? AND settled_at IS NULL ORDER BY message_key::text",
        ),
        "SELECT DISTINCT message_key FROM ingress_effect_descendants WHERE descendant_key = ? AND settled_at IS NULL ORDER BY message_key",
    );
    let mut rows = tx
        .query(&query, crate::db_params![descendant.to_string()])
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
    prepared: Option<&crate::ingress_substrate::PreparedAttestedReceiptWriter>,
    message_key: MessageKey,
    effect: &IngressEffectKey,
) -> Result<(), IngressUowError> {
    if let Some(prepared) = prepared.filter(|prepared| prepared.uses_definer_api_candidate()) {
        let api = DefinerApiCandidateContext::from_prepared(prepared)
            .ok_or(IngressSubstrateError::InvalidDefinerApiResult)?;
        return ensure_intent_with_candidate_api(tx, &api, message_key, effect).await;
    }
    let query = crate::ingress_substrate::prepared_ingress_sql(tx.driver(), prepared,
        crate::ingress_substrate::PreparedIngressRelation::Effects,
        ("SELECT 1 FROM ", " WHERE message_key = ?::uuid AND kind = ? AND semantic_identity_hash = ?"),
        "SELECT 1 FROM ingress_effect_intents WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ?");
    let mut rows = tx
        .query(
            &query,
            crate::db_params![
                message_key.to_storage().to_string(),
                effect.storage_kind(),
                identity_hash(effect).to_vec()
            ],
        )
        .await?;
    if rows.next().await?.is_none() {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}
