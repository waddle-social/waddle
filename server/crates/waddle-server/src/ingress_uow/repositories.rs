pub use super::extension_grants::ExtensionGrantRepository;
use crate::db::{Row, Transaction, WriteTransaction};
use crate::inbox::InboxTxError;
use crate::ingress::EffectReceiptKey;
#[cfg(any(test, feature = "test-support"))]
use crate::ingress_substrate::EnteredTransaction;
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use jid::BareJid;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;
use waddle_xmpp::auth::AuthenticatedPrincipalRef;
use waddle_xmpp::inbox::storage::GroupchatNotificationRecovery;
use waddle_xmpp::inbox::InboxEntry;
use waddle_xmpp::ingress::{
    AliasResolution, DeliveryKey, IngressEffectIntent, IngressEffectKey, IngressEffectKind,
    IngressOrdinal, MessageKey, NormalizedTarget, SemanticDigest, SmIngressId, WireHandledCount,
};
use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage, MamTxStoreOutcome};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp_core::xep0359::OriginId;

use crate::db::Database;
use crate::ingress_substrate::{
    self, EffectReceiptKind, MessageEnvelope, MessageWriteOutcome, TerminalizeOutcome,
};
use crate::ingress_uow::{IngressUowError, IngressUowTransaction};
use crate::server::routes::interpret::effects::room::PlannedGroupchatNotificationRecovery;

const ROOM_SNAPSHOT_SQL: &str =
    "SELECT lifecycle_id, revision FROM clustering_muc_rooms WHERE room_jid = ?";

/// The stored room generation is the one the admission coordinates name.
fn room_snapshot_current(
    row: &Row,
    coordinates: waddle_xmpp::muc::durable::RoomCommittedCoordinates,
) -> Result<(), IngressUowError> {
    let lifecycle: Option<String> = row.get(0)?;
    let revision: Option<i64> = row.get(1)?;
    if lifecycle.as_deref() != Some(coordinates.lifecycle.to_string().as_str())
        || revision != Some(coordinates.revision.as_i64())
    {
        return Err(IngressUowError::RoomGenerationStale);
    }
    Ok(())
}

fn projection_thread(
    entry: &InboxEntry,
) -> Result<Option<waddle_xmpp_core::mam::ThreadId>, InboxTxError> {
    entry
        .thread_id
        .as_ref()
        .filter(|thread| !thread.is_empty())
        .map(|thread| {
            waddle_xmpp_core::mam::ThreadId::try_new(thread.clone())
                .ok_or(InboxTxError::InvalidProjectionThread)
        })
        .transpose()
}

/// Whether a projection that has no delivery record under another message
/// still has to be recorded: `false` when this message already recorded it.
fn projection_unrecorded(
    recorded: Option<MessageKey>,
    message_key: MessageKey,
) -> Result<bool, IngressUowError> {
    if recorded.is_some_and(|recorded| recorded != message_key) {
        return Err(ingress_substrate::IngressSubstrateError::DeliveryKeyConflict.into());
    }
    Ok(recorded.is_none())
}

/// Whether recording the delivery makes this transaction the one that applies
/// the projection.
fn projection_applies(outcome: MessageWriteOutcome) -> Result<bool, IngressUowError> {
    match outcome {
        MessageWriteOutcome::Recorded => Ok(true),
        MessageWriteOutcome::AlreadyRecorded => Ok(false),
        MessageWriteOutcome::MessageVanished => Err(InboxTxError::ProjectionMessageMissing.into()),
    }
}

fn notification_recovery(
    message_key: MessageKey,
    recovery: PlannedGroupchatNotificationRecovery,
) -> GroupchatNotificationRecovery {
    GroupchatNotificationRecovery {
        message_key,
        key: recovery.key,
        sender_jid: recovery.sender_jid,
        is_live_occupant: recovery.is_live_occupant,
        room_members_only: recovery.room_members_only,
        sender_can_broadcast_channel_mention: recovery.sender_can_broadcast_channel_mention,
        created_at_ms: recovery.created_at_ms,
    }
}

/// The order the archive counters are locked in: sorted, without duplicates.
fn canonical_archive_order(archives: &[BareJid]) -> Vec<&BareJid> {
    let mut ordered: Vec<&BareJid> = archives.iter().collect();
    ordered.sort();
    ordered.dedup();
    ordered
}

/// Repository for MAM archive rows written inside the ingress transaction.
#[derive(Debug, Default, Clone, Copy)]
pub struct MamArchiveRepository;

impl MamArchiveRepository {
    /// Lock every archive's ordinal counter in canonical order before any
    /// archive row is written, so two transactions that write the same pair
    /// of archives in opposite plan order (a DM and its reply, a MUC private
    /// message and its answer) queue on the counters instead of deadlocking.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn lock_sequences(
        transaction: &mut IngressUowTransaction<'_>,
        archives: &[BareJid],
    ) -> Result<(), IngressUowError> {
        for archive in canonical_archive_order(archives) {
            waddle_xmpp::mam::lock_archive_sequence(&mut **transaction.transaction_mut(), archive)
                .await
                .map_err(waddle_xmpp::mam::MamTxStoreError::Database)?;
        }
        Ok(())
    }

    /// [`Self::lock_sequences`] inside a synchronous write closure.
    pub(crate) fn lock_sequences_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        archives: &[BareJid],
    ) -> Result<(), IngressUowError> {
        for archive in canonical_archive_order(archives) {
            waddle_xmpp::mam::lock_archive_sequence_sync(tx, archive)
                .map_err(waddle_xmpp::mam::MamTxStoreError::Database)?;
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn store(
        transaction: &mut IngressUowTransaction<'_>,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
        expectation: ArchiveExpectation,
    ) -> Result<MamTxStoreOutcome, IngressUowError> {
        let outcome = waddle_xmpp::mam::store_archived_message(
            &mut **transaction.transaction_mut(),
            archive_jid,
            message,
            expectation,
        )
        .await?;
        Ok(outcome)
    }

    /// [`Self::store`] inside a synchronous write closure.
    pub(crate) fn store_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
        expectation: ArchiveExpectation,
    ) -> Result<MamTxStoreOutcome, IngressUowError> {
        Ok(waddle_xmpp::mam::store_archived_message_sync(
            tx,
            archive_jid,
            message,
            expectation,
        )?)
    }
}

/// Repository for inbox projections written inside the ingress transaction.
#[derive(Debug, Default, Clone, Copy)]
pub struct InboxRepository;

impl InboxRepository {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn upsert(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
    ) -> Result<InboxEntry, IngressUowError> {
        Self::apply_once(transaction, message_key, user, entry, increment_unread).await
    }

    /// Apply a message's projection once, including its unread/reply increments.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn apply_once(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
    ) -> Result<InboxEntry, IngressUowError> {
        Self::apply_projection(transaction, message_key, user, entry, increment_unread)
            .await
            .map(|(entry, _)| entry)
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn apply_projection(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
    ) -> Result<(InboxEntry, bool), IngressUowError> {
        let thread = projection_thread(&entry)?;
        let apply = Self::record_projection(
            transaction,
            message_key,
            user,
            &entry.partner,
            thread.as_ref(),
        )
        .await?;
        let tx = transaction.transaction_mut();
        let entry = if apply {
            crate::inbox::upsert_in_prepared_transaction(tx, user, entry, increment_unread).await?
        } else {
            crate::inbox::get_in_prepared_transaction(tx, user, &entry).await?
        };
        Ok((entry, apply))
    }

    /// [`Self::apply_projection`] inside a synchronous write closure.
    fn apply_projection_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
    ) -> Result<(InboxEntry, bool), IngressUowError> {
        let thread = projection_thread(&entry)?;
        let apply = Self::record_projection_in_write(
            tx,
            message_key,
            user,
            &entry.partner,
            thread.as_ref(),
        )?;
        let entry = if apply {
            crate::inbox::upsert_in_write(tx, user, entry, increment_unread)?
        } else {
            crate::inbox::get_in_write(tx, user, &entry)?
        };
        Ok((entry, apply))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn record_projection(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        user: &BareJid,
        partner: &BareJid,
        thread: Option<&waddle_xmpp_core::mam::ThreadId>,
    ) -> Result<bool, IngressUowError> {
        let key = DeliveryKey::inbox_projection(message_key, user, (partner, thread));
        let recorded = DeliveryEffectRepository::lookup(transaction, key).await?;
        if !projection_unrecorded(recorded, message_key)? {
            return Ok(false);
        }
        // Recording locks the canonical row before the projection write.
        // A concurrent retry that wins that lock first returns AlreadyRecorded.
        projection_applies(DeliveryEffectRepository::record(transaction, key, message_key).await?)
    }

    /// [`Self::record_projection`] inside a synchronous write closure.
    pub(super) fn record_projection_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        user: &BareJid,
        partner: &BareJid,
        thread: Option<&waddle_xmpp_core::mam::ThreadId>,
    ) -> Result<bool, IngressUowError> {
        let key = DeliveryKey::inbox_projection(message_key, user, (partner, thread));
        let recorded = DeliveryEffectRepository::lookup_in_write(tx, key)?;
        if !projection_unrecorded(recorded, message_key)? {
            return Ok(false);
        }
        projection_applies(DeliveryEffectRepository::record_in_write(
            tx,
            key,
            message_key,
        )?)
    }

    /// Upsert an inbox row and its groupchat notification recovery item once in
    /// the same ingress transaction.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn upsert_with_groupchat_notification_recovery(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
        recovery: PlannedGroupchatNotificationRecovery,
    ) -> Result<InboxEntry, IngressUowError> {
        let (entry, _) =
            Self::apply_projection(transaction, message_key, user, entry, increment_unread).await?;
        crate::inbox::insert_groupchat_notification_recovery_in_transaction(
            transaction.transaction_mut(),
            notification_recovery(message_key, recovery),
        )
        .await?;
        Ok(entry)
    }

    /// [`Self::apply_once`] inside a synchronous write closure.
    pub(crate) fn apply_once_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
    ) -> Result<InboxEntry, IngressUowError> {
        Self::apply_projection_in_write(tx, message_key, user, entry, increment_unread)
            .map(|(entry, _)| entry)
    }

    /// [`Self::upsert_with_groupchat_notification_recovery`] inside a
    /// synchronous write closure.
    pub(crate) fn upsert_with_groupchat_notification_recovery_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        user: &BareJid,
        entry: InboxEntry,
        increment_unread: bool,
        recovery: PlannedGroupchatNotificationRecovery,
    ) -> Result<InboxEntry, IngressUowError> {
        let (entry, _) =
            Self::apply_projection_in_write(tx, message_key, user, entry, increment_unread)?;
        crate::inbox::insert_groupchat_notification_recovery_in_write(
            tx,
            notification_recovery(message_key, recovery),
        )?;
        Ok(entry)
    }
}

/// Repository for canonical ingress messages and their origin-id aliases.
#[derive(Debug, Default, Clone, Copy)]
pub struct CanonicalMessageRepository;

impl CanonicalMessageRepository {
    pub async fn lock(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::lock_message_for_child_in_prepared_transaction(tx, message_key)
            .await
            .map_err(|error| match error {
                ingress_substrate::IngressSubstrateError::Timeout => IngressUowError::Timeout,
                other => other.into(),
            })
    }

    /// [`Self::lock`] inside a synchronous write closure.
    pub(crate) fn lock_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        ingress_substrate::lock_message_for_child_in_write(tx, message_key).map_err(|error| {
            match error {
                ingress_substrate::IngressSubstrateError::Timeout => IngressUowError::Timeout,
                other => other.into(),
            }
        })
    }

    /// Check durable terminal state without taking the canonical row lock.
    pub async fn is_terminal(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(IS_TERMINAL_SQL, message_key_params(message_key))
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// [`Self::is_terminal`] inside a synchronous write closure.
    pub(crate) fn is_terminal_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        Ok(tx
            .query_one(IS_TERMINAL_SQL, message_key_params(message_key))?
            .is_some())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn record_message(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        digest: &SemanticDigest,
        envelope: Option<&MessageEnvelope>,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::record_message_in_prepared_transaction(
            tx,
            message_key,
            digest,
            envelope,
            None,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::record_message`] inside a synchronous write closure.
    pub fn record_message_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        digest: &SemanticDigest,
        envelope: Option<&MessageEnvelope>,
    ) -> Result<(), IngressUowError> {
        ingress_substrate::record_message_in_write(tx, message_key, digest, envelope, None)
            .map(|_| ())
            .map_err(Into::into)
    }

    /// [`Self::assert_room_snapshot`] inside a synchronous write closure.
    pub(crate) fn assert_room_snapshot_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        room: &BareJid,
        coordinates: waddle_xmpp::muc::durable::RoomCommittedCoordinates,
    ) -> Result<(), IngressUowError> {
        let row = tx
            .query_one(ROOM_SNAPSHOT_SQL, crate::db_params![room.to_string()])?
            .ok_or(IngressUowError::RoomGenerationStale)?;
        room_snapshot_current(&row, coordinates)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn record_room_canonical_envelope(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        envelope: &MessageEnvelope,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::record_room_envelope_in_prepared_transaction(tx, message_key, envelope)
            .await
            .map_err(Into::into)
    }

    /// [`Self::record_room_canonical_envelope`] inside a synchronous write
    /// closure.
    pub fn record_room_canonical_envelope_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        envelope: &MessageEnvelope,
    ) -> Result<(), IngressUowError> {
        ingress_substrate::record_room_envelope_in_write(tx, message_key, envelope)
            .map_err(Into::into)
    }

    pub async fn load_envelope(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<Option<MessageEnvelope>, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::load_envelope_in_prepared_transaction(tx, message_key)
            .await
            .map_err(Into::into)
    }

    /// [`Self::load_envelope`] inside a synchronous write closure.
    pub(crate) fn load_envelope_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<Option<MessageEnvelope>, IngressUowError> {
        ingress_substrate::load_envelope_in_write(tx, message_key).map_err(Into::into)
    }

    /// Read the original acceptance time while holding the canonical lock.
    pub async fn created_at(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<DateTime<Utc>, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(
                CREATED_AT_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .await?;
        created_at_of(rows.next().await?)
    }

    /// [`Self::created_at`] inside a synchronous write closure.
    pub(crate) fn created_at_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<DateTime<Utc>, IngressUowError> {
        created_at_of(tx.query_one(
            CREATED_AT_SQL,
            crate::db_params![message_key.to_storage().to_string()],
        )?)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn resolve_and_record_alias(
        transaction: &mut IngressUowTransaction<'_>,
        sender: &BareJid,
        target: &NormalizedTarget,
        origin_id: &OriginId,
        digest: &SemanticDigest,
        mint: impl FnOnce() -> MessageKey,
    ) -> Result<AliasResolution, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::resolve_alias_in_prepared_transaction(
            tx, sender, target, origin_id, digest, None, mint,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::resolve_and_record_alias`] inside a synchronous write closure.
    pub fn resolve_and_record_alias_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sender: &BareJid,
        target: &NormalizedTarget,
        origin_id: &OriginId,
        digest: &SemanticDigest,
        mint: impl FnOnce() -> MessageKey,
    ) -> Result<AliasResolution, IngressUowError> {
        ingress_substrate::resolve_alias_in_write(tx, sender, target, origin_id, digest, None, mint)
            .map_err(Into::into)
    }

    /// Assert an already-recorded origin alias without creating or repairing it.
    /// PostgreSQL retains parent and alias row locks through the transaction;
    /// SQLite relies on the transaction's BEGIN IMMEDIATE writer serialization.
    #[cfg(test)]
    pub(crate) async fn assert_relayed_alias(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        sender: &BareJid,
        target: &NormalizedTarget,
        origin_id: &OriginId,
        digest: &SemanticDigest,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::assert_relayed_alias_in_prepared_transaction(
            tx,
            message_key,
            sender,
            target,
            origin_id,
            digest,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::assert_relayed_alias`] inside a synchronous write closure.
    pub fn assert_relayed_alias_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        sender: &BareJid,
        target: &NormalizedTarget,
        origin_id: &OriginId,
        digest: &SemanticDigest,
    ) -> Result<(), IngressUowError> {
        ingress_substrate::assert_relayed_alias_in_write(
            tx,
            message_key,
            sender,
            target,
            origin_id,
            digest,
        )
        .map_err(Into::into)
    }

    /// Reopen a canonical row when reconciliation adds a new obligation.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn clear_terminal(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        if !Self::lock(transaction, message_key).await? {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        let tx = transaction.transaction_mut();
        tx.execute(
            CLEAR_TERMINAL_SQL,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await?;
        Ok(())
    }

    /// [`Self::clear_terminal`] inside a synchronous write closure.
    pub fn clear_terminal_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<(), IngressUowError> {
        if !Self::lock_in_write(tx, message_key)? {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        tx.execute(
            CLEAR_TERMINAL_SQL,
            crate::db_params![message_key.to_storage().to_string()],
        )?;
        Ok(())
    }

    pub async fn terminalize(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        proven_terminal_at: DateTime<Utc>,
    ) -> Result<TerminalizeOutcome, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::terminalize_message_in_prepared_transaction(
            tx,
            message_key,
            proven_terminal_at,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::terminalize`] inside a synchronous write closure.
    pub(crate) fn terminalize_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        proven_terminal_at: DateTime<Utc>,
    ) -> Result<TerminalizeOutcome, IngressUowError> {
        ingress_substrate::terminalize_message_in_write(tx, message_key, proven_terminal_at)
            .map_err(Into::into)
    }
}

/// Repository for exact stream-management ingress references.
#[derive(Debug, Default, Clone, Copy)]
pub struct SmIngressRepository;

impl SmIngressRepository {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn insert_sm_ref(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
        wire_h: WireHandledCount,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::insert_sm_ref_in_prepared_transaction(
            tx,
            sm_ingress_id,
            ordinal,
            wire_h,
            message_key,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::insert_sm_ref`] inside a synchronous write closure.
    pub fn insert_sm_ref_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
        wire_h: WireHandledCount,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressUowError> {
        ingress_substrate::insert_sm_ref_in_write(tx, sm_ingress_id, ordinal, wire_h, message_key)
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn lookup_wire_binding(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        wire_h: WireHandledCount,
    ) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::lookup_wire_binding_in_prepared_transaction(tx, sm_ingress_id, wire_h)
            .await
            .map_err(Into::into)
    }

    /// [`Self::lookup_wire_binding`] inside a synchronous write closure.
    pub fn lookup_wire_binding_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        wire_h: WireHandledCount,
    ) -> Result<Option<(MessageKey, IngressOrdinal)>, IngressUowError> {
        ingress_substrate::lookup_wire_binding_in_write(tx, sm_ingress_id, wire_h)
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn lookup(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
    ) -> Result<Option<MessageKey>, IngressUowError> {
        lookup_message_key(
            transaction,
            LOOKUP_REF_SQL,
            stream_ref_params(sm_ingress_id, ordinal),
        )
        .await
    }

    /// [`Self::lookup`] inside a synchronous write closure.
    fn lookup_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
    ) -> Result<Option<MessageKey>, IngressUowError> {
        tx.query_one(LOOKUP_REF_SQL, stream_ref_params(sm_ingress_id, ordinal))?
            .map(decode_message_key)
            .transpose()
    }

    /// Read an indexed, bounded reference page, retaining the exact ordinals
    /// so retirement cannot delete references outside this page.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn refs_for_stream_batch(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        limit: u32,
    ) -> Result<Vec<(IngressOrdinal, MessageKey)>, IngressUowError> {
        let mut rows = transaction
            .transaction_mut()
            .query(
                REFS_FOR_STREAM_SQL,
                refs_for_stream_params(sm_ingress_id, limit),
            )
            .await?;
        let mut refs = Vec::new();
        while let Some(row) = rows.next().await? {
            refs.push(decode_stream_ref(&row)?);
        }
        Ok(refs)
    }

    /// [`Self::refs_for_stream_batch`] inside a synchronous write closure.
    pub(crate) fn refs_for_stream_batch_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        limit: u32,
    ) -> Result<Vec<(IngressOrdinal, MessageKey)>, IngressUowError> {
        let mut rows = tx.query(
            REFS_FOR_STREAM_SQL,
            refs_for_stream_params(sm_ingress_id, limit),
        )?;
        let mut refs = Vec::new();
        while let Some(row) = rows.next_row() {
            refs.push(decode_stream_ref(&row)?);
        }
        Ok(refs)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn delete_stream_ref(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
    ) -> Result<u64, IngressUowError> {
        let message_key = Self::lookup(transaction, sm_ingress_id, ordinal).await?;
        if let Some(key) = message_key {
            CanonicalMessageRepository::lock(transaction, key).await?;
        }
        let tx = transaction.transaction_mut();
        let deleted = tx
            .execute(DELETE_REF_SQL, stream_ref_params(sm_ingress_id, ordinal))
            .await?;
        if let Some(key) = message_key {
            ingress_substrate::refresh_retention_with_db_clock(tx, key).await?;
        }
        Ok(deleted)
    }

    /// [`Self::delete_stream_ref`] inside a synchronous write closure: the
    /// same statements in the same order.
    pub(crate) fn delete_stream_ref_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        ordinal: IngressOrdinal,
    ) -> Result<u64, IngressUowError> {
        let message_key = Self::lookup_in_write(tx, sm_ingress_id, ordinal)?;
        if let Some(key) = message_key {
            CanonicalMessageRepository::lock_in_write(tx, key)?;
        }
        let deleted = tx.execute(DELETE_REF_SQL, stream_ref_params(sm_ingress_id, ordinal))?;
        if let Some(key) = message_key {
            ingress_substrate::refresh_retention_with_db_clock_in_write(tx, key)?;
        }
        Ok(deleted)
    }
}

const IS_TERMINAL_SQL: &str =
    "SELECT 1 FROM ingress_messages WHERE message_key = ? AND terminal_at IS NOT NULL";

const RECEIPT_KEYS_SQL: &str =
    "SELECT kind, semantic_identity_hash FROM ingress_effect_receipts WHERE message_key = ?";

fn message_key_params(message_key: MessageKey) -> Vec<crate::db::Value> {
    crate::db_params![message_key.to_storage().to_string()]
}

fn decode_receipt_key(row: &Row) -> Result<EffectReceiptKey, IngressUowError> {
    let kind: i64 = row.get(0)?;
    let hash: Vec<u8> = row.get(1)?;
    let semantic_identity_hash: [u8; 32] = hash
        .try_into()
        .map_err(|_| IngressUowError::InvalidStoredReceiptHash)?;
    Ok(EffectReceiptKey {
        kind: EffectReceiptKind::from_storage(
            i32::try_from(kind).map_err(|_| IngressUowError::InvalidStoredReceiptHash)?,
        ),
        semantic_identity_hash,
    })
}

const LOOKUP_REF_SQL: &str =
    "SELECT message_key FROM ingress_sm_refs WHERE sm_ingress_id = ? AND ingress_ordinal = ?";

const DELETE_REF_SQL: &str =
    "DELETE FROM ingress_sm_refs WHERE sm_ingress_id = ? AND ingress_ordinal = ?";

const REFS_FOR_STREAM_SQL: &str = "SELECT ingress_ordinal, message_key FROM ingress_sm_refs WHERE sm_ingress_id = ? ORDER BY ingress_ordinal LIMIT ?";

fn stream_ref_params(sm_ingress_id: SmIngressId, ordinal: IngressOrdinal) -> Vec<crate::db::Value> {
    crate::db_params![
        sm_ingress_id.to_storage().to_string(),
        ordinal.to_storage().to_string(),
    ]
}

fn refs_for_stream_params(sm_ingress_id: SmIngressId, limit: u32) -> Vec<crate::db::Value> {
    crate::db_params![sm_ingress_id.to_storage().to_string(), i64::from(limit)]
}

/// One `(ordinal, message_key)` row of a stream's reference page.
fn decode_stream_ref(row: &Row) -> Result<(IngressOrdinal, MessageKey), IngressUowError> {
    let ordinal: String = row.get(0)?;
    let ordinal = ordinal
        .parse::<u64>()
        .ok()
        .and_then(|value| IngressOrdinal::from_storage(value).ok())
        .ok_or(ingress_substrate::IngressSubstrateError::InvalidStoredStream)?;
    let key: String = row.get(1)?;
    let key = key
        .parse::<Uuid>()
        .map(MessageKey::from_storage)
        .map_err(|_| ingress_substrate::IngressSubstrateError::InvalidStoredMessageKey)?;
    Ok((ordinal, key))
}

pub use ingress_substrate::FrontierOutcome;

/// Repository for ingress-stream enrollment and its contiguous frontier.
#[derive(Debug, Default, Clone, Copy)]
pub struct SmIngressStreamRepository;

impl SmIngressStreamRepository {
    /// Enroll the identity reserved by ingress admission, retaining the stream uniqueness check.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn mint_reserved(
        transaction: &mut IngressUowTransaction<'_>,
        stream_id: &SmSessionId,
        id: SmIngressId,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        tx.execute(MINT_STREAM_SQL, mint_params(stream_id, id))
            .await?;
        Ok(())
    }

    /// [`Self::mint_reserved`] inside a synchronous write closure.
    pub fn mint_reserved_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        stream_id: &SmSessionId,
        id: SmIngressId,
    ) -> Result<(), IngressUowError> {
        tx.execute(MINT_STREAM_SQL, mint_params(stream_id, id))?;
        Ok(())
    }

    /// Bounded keyset scan; stream rows themselves retain retirement responsibility.
    pub async fn retirement_candidates(
        transaction: &mut IngressUowTransaction<'_>,
        after: Option<&SmSessionId>,
        limit: u32,
    ) -> Result<Vec<SmSessionId>, IngressUowError> {
        let mut rows = match after {
            Some(after) => transaction.transaction_mut().query(
                "SELECT stream_id FROM ingress_sm_streams WHERE stream_id > ? ORDER BY stream_id LIMIT ?",
                crate::db_params![after.as_str(), i64::from(limit)],
            ).await?,
            None => transaction.transaction_mut().query(
                "SELECT stream_id FROM ingress_sm_streams ORDER BY stream_id LIMIT ?",
                crate::db_params![i64::from(limit)],
            ).await?,
        };
        let mut streams = Vec::new();
        while let Some(row) = rows.next().await? {
            streams.push(SmSessionId::new(row.get::<String>(0)?));
        }
        Ok(streams)
    }

    /// Mint the one durable ingress row for a freshly SM-enabled stream.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn mint(
        transaction: &mut IngressUowTransaction<'_>,
        stream_id: &SmSessionId,
    ) -> Result<SmIngressId, IngressUowError> {
        let tx = transaction.transaction_mut();
        let minted = SmIngressId::new();
        let inserted = tx
            .execute(MINT_STREAM_SQL, mint_params(stream_id, minted))
            .await?;
        if inserted == 1 {
            return Ok(minted);
        }
        let mut rows = tx
            .query(SELECT_STREAM_ID_SQL, stream_id_params(stream_id))
            .await?;
        decode_minted_stream(rows.next().await?)
    }

    /// [`Self::mint`] inside a synchronous write closure.
    pub(crate) fn mint_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        stream_id: &SmSessionId,
    ) -> Result<SmIngressId, IngressUowError> {
        let minted = SmIngressId::new();
        let inserted = tx.execute(MINT_STREAM_SQL, mint_params(stream_id, minted))?;
        if inserted == 1 {
            return Ok(minted);
        }
        decode_minted_stream(tx.query_one(SELECT_STREAM_ID_SQL, stream_id_params(stream_id))?)
    }

    /// Lock a stream protected by this database's single-node write transaction.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn lock_single_node(
        transaction: &mut IngressUowTransaction<'_>,
        stream_id: &SmSessionId,
    ) -> Result<Option<(SmIngressId, u64)>, IngressUowError> {
        Self::lock_stream(transaction, stream_id).await
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn lock_stream(
        transaction: &mut IngressUowTransaction<'_>,
        stream_id: &SmSessionId,
    ) -> Result<Option<(SmIngressId, u64)>, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(
                LOCK_STREAM_SQL,
                crate::db_params![stream_id.as_str().to_string()],
            )
            .await?;
        decode_locked_stream(rows.next().await?)
    }

    /// [`Self::lock_single_node`] inside a synchronous write closure.
    pub fn lock_single_node_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        stream_id: &SmSessionId,
    ) -> Result<Option<(SmIngressId, u64)>, IngressUowError> {
        decode_locked_stream(tx.query_one(
            LOCK_STREAM_SQL,
            crate::db_params![stream_id.as_str().to_string()],
        )?)
    }

    pub async fn lookup_unclaimed(
        transaction: &mut IngressUowTransaction<'_>,
        stream_id: &SmSessionId,
    ) -> Result<Option<SmIngressId>, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(SELECT_STREAM_ID_SQL, stream_id_params(stream_id))
            .await?;
        rows.next()
            .await?
            .as_ref()
            .map(decode_stream_id)
            .transpose()
    }

    /// [`Self::lookup_unclaimed`] inside a synchronous write closure.
    pub(crate) fn lookup_unclaimed_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        stream_id: &SmSessionId,
    ) -> Result<Option<SmIngressId>, IngressUowError> {
        tx.query_one(SELECT_STREAM_ID_SQL, stream_id_params(stream_id))?
            .as_ref()
            .map(decode_stream_id)
            .transpose()
    }

    /// Advance the contiguous ordinal and its exposable wire checkpoint atomically.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn advance_frontier(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        offered: IngressOrdinal,
        checkpoint_h: WireHandledCount,
    ) -> Result<FrontierOutcome, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::advance_frontier_in_prepared_transaction(
            tx,
            sm_ingress_id,
            offered,
            checkpoint_h,
        )
        .await
        .map_err(Into::into)
    }

    /// [`Self::advance_frontier`] inside a synchronous write closure.
    pub fn advance_frontier_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        offered: IngressOrdinal,
        checkpoint_h: WireHandledCount,
    ) -> Result<FrontierOutcome, IngressUowError> {
        ingress_substrate::advance_frontier_in_write(tx, sm_ingress_id, offered, checkpoint_h)
            .map_err(Into::into)
    }

    pub async fn flush_checkpoint(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
        h: WireHandledCount,
    ) -> Result<(), IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::flush_checkpoint_in_prepared_transaction(tx, sm_ingress_id, h)
            .await
            .map_err(Into::into)
    }

    /// [`Self::flush_checkpoint`] inside a synchronous write closure.
    pub fn flush_checkpoint_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        sm_ingress_id: SmIngressId,
        h: WireHandledCount,
    ) -> Result<(), IngressUowError> {
        ingress_substrate::flush_checkpoint_in_write(tx, sm_ingress_id, h).map_err(Into::into)
    }

    pub async fn load_stream_checkpoint(
        transaction: &mut IngressUowTransaction<'_>,
        sm_ingress_id: SmIngressId,
    ) -> Result<Option<WireHandledCount>, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::load_stream_checkpoint_in_prepared_transaction(tx, sm_ingress_id)
            .await
            .map_err(Into::into)
    }

    /// Delete an unclaimed stream's row inside a synchronous write closure.
    pub(crate) fn delete_unclaimed_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        stream_id: &SmSessionId,
    ) -> Result<u64, IngressUowError> {
        tx.execute(DELETE_STREAM_SQL, stream_id_params(stream_id))
            .map_err(Into::into)
    }
}

const MINT_STREAM_SQL: &str = "INSERT INTO ingress_sm_streams (sm_ingress_id, stream_id) VALUES (?, ?) ON CONFLICT (stream_id) DO NOTHING";

const SELECT_STREAM_ID_SQL: &str =
    "SELECT sm_ingress_id FROM ingress_sm_streams WHERE stream_id = ?";

const DELETE_STREAM_SQL: &str = "DELETE FROM ingress_sm_streams WHERE stream_id = ?";

const LOCK_STREAM_SQL: &str = "SELECT sm_ingress_id, CAST(handled_ordinal AS TEXT) FROM ingress_sm_streams WHERE stream_id = ?";

fn mint_params(stream_id: &SmSessionId, id: SmIngressId) -> Vec<crate::db::Value> {
    crate::db_params![id.to_storage().to_string(), stream_id.as_str().to_owned()]
}

fn stream_id_params(stream_id: &SmSessionId) -> Vec<crate::db::Value> {
    crate::db_params![stream_id.as_str().to_string()]
}

fn decode_stream_id(row: &Row) -> Result<SmIngressId, IngressUowError> {
    let id: String = row.get(0)?;
    id.parse::<Uuid>()
        .map(SmIngressId::from_storage)
        .map_err(|_| IngressUowError::InvalidStoredSmIngressId)
}

/// The identity the stream's own row holds after a mint found it present.
fn decode_minted_stream(row: Option<Row>) -> Result<SmIngressId, IngressUowError> {
    decode_stream_id(&row.ok_or(IngressUowError::SmIngressStreamMissing)?)
}

/// The identity and contiguous frontier of the stream row a lock read.
fn decode_locked_stream(row: Option<Row>) -> Result<Option<(SmIngressId, u64)>, IngressUowError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.get(0)?;
    let frontier: String = row.get(1)?;
    let id = id
        .parse::<Uuid>()
        .map(SmIngressId::from_storage)
        .map_err(|_| IngressUowError::InvalidStoredSmIngressId)?;
    let frontier = frontier
        .parse::<u64>()
        .map_err(|_| IngressUowError::InvalidStoredFrontier)?;
    Ok(Some((id, frontier)))
}

const CLEAR_TERMINAL_SQL: &str = "UPDATE ingress_messages SET terminal_at = NULL, retention_eligible_at = NULL WHERE message_key = ? AND terminal_at IS NOT NULL";

const CREATED_AT_SQL: &str = "SELECT created_at FROM ingress_messages WHERE message_key = ?";

fn created_at_of(row: Option<Row>) -> Result<DateTime<Utc>, IngressUowError> {
    let timestamp: String = row
        .ok_or(IngressUowError::EffectIntentMessageMissing)?
        .get(0)?;
    DateTime::parse_from_rfc3339(&timestamp)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|_| IngressUowError::InvalidStoredMessageTimestamp)
}

const CONTAINS_RECEIPT_SQL: &str = "SELECT 1 FROM ingress_effect_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ?";

fn contains_receipt_params(
    message_key: MessageKey,
    kind: EffectReceiptKind,
    hash: &[u8; 32],
) -> Vec<crate::db::Value> {
    crate::db_params![
        message_key.to_storage().to_string(),
        kind.to_storage(),
        hash.to_vec()
    ]
}

/// Repository for completed durable and post-commit ingress effects.
#[derive(Debug, Default, Clone, Copy)]
pub struct EffectReceiptRepository;

impl EffectReceiptRepository {
    pub async fn contains(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<bool, IngressUowError> {
        let mut rows = transaction
            .transaction_mut()
            .query(
                CONTAINS_RECEIPT_SQL,
                contains_receipt_params(message_key, kind, hash),
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// [`Self::contains`] inside a synchronous write closure.
    pub(crate) fn contains_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<bool, IngressUowError> {
        Ok(tx
            .query_one(
                CONTAINS_RECEIPT_SQL,
                contains_receipt_params(message_key, kind, hash),
            )?
            .is_some())
    }

    pub async fn record_receipt(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<(), IngressUowError> {
        ingress_substrate::record_receipt(transaction.transaction_mut(), message_key, kind, hash)
            .await
            .map_err(Into::into)
    }

    /// [`Self::record_receipt`] inside a synchronous write closure.
    pub(crate) fn record_receipt_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<(), IngressUowError> {
        ingress_substrate::record_receipt_in_write(tx, message_key, kind, hash).map_err(Into::into)
    }

    pub async fn receipts_complete(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        ingress_substrate::receipts_complete(transaction.transaction_mut(), message_key)
            .await
            .map_err(Into::into)
    }

    /// [`Self::receipts_complete`] inside a synchronous write closure.
    pub(crate) fn receipts_complete_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<bool, IngressUowError> {
        ingress_substrate::receipts_complete_in_write(tx, message_key).map_err(Into::into)
    }

    /// Every receipt identity recorded for the row, loaded in one query so a
    /// high-fanout row (thousands of intents) can be classified inside a
    /// bounded maintenance deadline instead of one lookup per intent.
    pub async fn keys(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<Vec<EffectReceiptKey>, IngressUowError> {
        let mut rows = transaction
            .transaction_mut()
            .query(RECEIPT_KEYS_SQL, message_key_params(message_key))
            .await?;
        let mut keys = Vec::new();
        while let Some(row) = rows.next().await? {
            keys.push(decode_receipt_key(&row)?);
        }
        Ok(keys)
    }

    /// [`Self::keys`] inside a synchronous write closure.
    pub(crate) fn keys_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<Vec<EffectReceiptKey>, IngressUowError> {
        let mut rows = tx.query(RECEIPT_KEYS_SQL, message_key_params(message_key))?;
        let mut keys = Vec::new();
        while let Some(row) = rows.next_row() {
            keys.push(decode_receipt_key(&row)?);
        }
        Ok(keys)
    }

    /// Receipts present for the row, for maintenance progress accounting.
    pub async fn record_receipt_pooled(
        db: &Database,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<(), IngressUowError> {
        #[cfg(test)]
        let _ =
            super::settlement::POOLED_RECEIPT_WRITES.try_with(|count| count.set(count.get() + 1));
        ingress_substrate::record_receipt_pooled(db, message_key, kind, hash)
            .await
            .map_err(Into::into)
    }

    /// [`Self::record_receipt_pooled`] when `db` holds the intent the receipt
    /// settles; `false`, with nothing recorded, when it does not.
    pub(crate) async fn record_owed_receipt_pooled(
        db: &Database,
        message_key: MessageKey,
        kind: EffectReceiptKind,
        hash: &[u8; 32],
    ) -> Result<bool, IngressUowError> {
        ingress_substrate::record_owed_receipt_pooled(db, message_key, kind, hash)
            .await
            .map_err(Into::into)
    }
}

/// Reconciliation preserves committed authority while repairing missing effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileVerdict {
    FirstCommit,
    Consistent,
    Repaired {
        inserted: Vec<IngressEffectKey>,
    },
    Contradiction {
        kind: IngressEffectKind,
        recorded: IngressEffectKey,
        planned: IngressEffectKey,
    },
    Divergent {
        kinds: Vec<IngressEffectKind>,
    },
}

/// Repository for inert, deterministic effect-intent rows.
#[derive(Debug, Default, Clone, Copy)]
pub struct EffectIntentRepository;

impl EffectIntentRepository {
    /// Report a changed retry plan without allowing it to revise a sealed audience.
    pub(crate) fn compare_sealed_replan(
        recorded: &[IngressEffectIntent],
        planned: &[IngressEffectIntent],
    ) -> Result<ReconcileVerdict, IngressUowError> {
        let recorded = recorded
            .iter()
            .cloned()
            .map(|intent| RecordedEffect { ordinal: 0, intent })
            .collect::<Vec<_>>();
        let planned = canonical_effects(planned)?;
        let (verdict, omissions) = compare_effects(&recorded, &planned, true);
        Ok(match verdict {
            ReconcileVerdict::Repaired { .. } => ReconcileVerdict::Divergent {
                kinds: omissions
                    .iter()
                    .map(|intent| intent.kind())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            },
            verdict => verdict,
        })
    }

    /// Load payload-complete recorded authority while holding the canonical row lock.
    pub async fn load(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
    ) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(
                INTENT_MESSAGE_EXISTS_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .await?;
        if rows.next().await?.is_none() {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        drop(rows);
        Ok(load_effects(tx, message_key)
            .await?
            .into_iter()
            .map(|row| row.intent)
            .collect())
    }

    /// [`Self::load`] inside a synchronous write closure.
    pub(crate) fn load_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
    ) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
        if tx
            .query_one(
                INTENT_MESSAGE_EXISTS_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )?
            .is_none()
        {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        Ok(load_effects_in_write(tx, message_key)?
            .into_iter()
            .map(|row| row.intent)
            .collect())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn reconcile(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        planned: &[IngressEffectIntent],
        existing_authority: bool,
    ) -> Result<ReconcileVerdict, IngressUowError> {
        let tx = transaction.transaction_mut();
        Self::reconcile_prepared(tx, message_key, planned, existing_authority).await
    }

    #[cfg(test)]
    pub(super) async fn reconcile_on_transaction(
        transaction: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        planned: &[IngressEffectIntent],
        existing_authority: bool,
    ) -> Result<ReconcileVerdict, IngressUowError> {
        Self::reconcile_prepared(transaction, message_key, planned, existing_authority).await
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn reconcile_prepared(
        transaction: &mut EnteredTransaction<'_>,
        message_key: MessageKey,
        planned: &[IngressEffectIntent],
        existing_authority: bool,
    ) -> Result<ReconcileVerdict, IngressUowError> {
        let mut message = transaction
            .query(
                INTENT_MESSAGE_EXISTS_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )
            .await?;
        if message.next().await?.is_none() {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }
        drop(message);

        let planned = canonical_effects(planned)?;
        let recorded = load_effects(transaction, message_key).await?;
        let manifest =
            ingress_substrate::load_envelope_in_prepared_transaction(transaction, message_key)
                .await?
                .and_then(|envelope| envelope.room_manifest().cloned());
        let (verdict, inserts) =
            plan_reconcile(&recorded, &planned, manifest.as_ref(), existing_authority)?;
        if !inserts.is_empty() {
            ingress_substrate::invalidate_retention_in_prepared_transaction(
                transaction,
                message_key,
            )
            .await?;
        }
        for (ordinal, intent) in inserts {
            insert_effect(transaction, message_key, ordinal, intent).await?;
        }
        Ok(verdict)
    }

    /// [`Self::reconcile`] inside a synchronous write closure: the same
    /// statements in the same order and the same verdict.
    pub fn reconcile_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        planned: &[IngressEffectIntent],
        existing_authority: bool,
    ) -> Result<ReconcileVerdict, IngressUowError> {
        if tx
            .query_one(
                INTENT_MESSAGE_EXISTS_SQL,
                crate::db_params![message_key.to_storage().to_string()],
            )?
            .is_none()
        {
            return Err(IngressUowError::EffectIntentMessageMissing);
        }

        let planned = canonical_effects(planned)?;
        let recorded = load_effects_in_write(tx, message_key)?;
        let manifest = ingress_substrate::load_envelope_in_write(tx, message_key)?
            .and_then(|envelope| envelope.room_manifest().cloned());
        let (verdict, inserts) =
            plan_reconcile(&recorded, &planned, manifest.as_ref(), existing_authority)?;
        if !inserts.is_empty() {
            ingress_substrate::invalidate_retention_in_write(tx, message_key)?;
        }
        for (ordinal, intent) in inserts {
            insert_effect_in_write(tx, message_key, ordinal, intent)?;
        }
        Ok(verdict)
    }
}

/// What a reconciliation decides before it writes: the verdict and the
/// omitted obligations to insert, each with its ordinal.
type ReconcilePlan<'a> = (ReconcileVerdict, Vec<(u64, &'a IngressEffectIntent)>);

/// Decide a reconciliation from the recorded rows and the sealed manifest,
/// without touching storage.
fn plan_reconcile<'a>(
    recorded: &[RecordedEffect],
    planned: &'a [IngressEffectIntent],
    manifest: Option<&crate::ingress::room_manifest::FrozenRoomManifest>,
    existing_authority: bool,
) -> Result<ReconcilePlan<'a>, IngressUowError> {
    if let Some(manifest) = manifest {
        // Deferred system archives seal before their position is assigned.
        // Only a None -> stored ordinal refinement may differ from that
        // seal; proposed values must match the current authoritative row.
        if recorded.iter().any(|row| {
            !manifest
                .recorded_intents()
                .iter()
                .any(|frozen| super::archive_ordinal::archive_intent_matches(&row.intent, frozen))
        }) || manifest.recorded_intents().iter().any(|intent| {
            !recorded
                .iter()
                .any(|row| super::archive_ordinal::archive_intent_matches(&row.intent, intent))
        }) || planned.iter().any(|intent| {
            !recorded
                .iter()
                .any(|row| super::archive_ordinal::archive_intent_matches(&row.intent, intent))
        }) {
            return Err(IngressUowError::EffectIntentConflict);
        }
    }

    let (verdict, omissions) = compare_effects(recorded, planned, existing_authority);
    if matches!(verdict, ReconcileVerdict::Contradiction { .. }) {
        return Ok((verdict, Vec::new()));
    }
    let mut ordinal = recorded
        .iter()
        .map(|row| row.ordinal)
        .max()
        .map(|ordinal| {
            ordinal
                .checked_add(1)
                .ok_or(IngressUowError::EffectIntentOrdinalOverflow)
        })
        .transpose()?
        .unwrap_or(0);
    let mut inserts = Vec::with_capacity(omissions.len());
    for intent in omissions {
        inserts.push((ordinal, intent));
        ordinal = ordinal
            .checked_add(1)
            .ok_or(IngressUowError::EffectIntentOrdinalOverflow)?;
    }
    Ok((verdict, inserts))
}

struct RecordedEffect {
    ordinal: u64,
    intent: IngressEffectIntent,
}

fn canonical_effects(
    planned: &[IngressEffectIntent],
) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
    let mut canonical = BTreeMap::new();
    for intent in planned {
        // Normalize recipient ordering through the frozen codec before comparing.
        let normalized = intent.with_encoded_v1(IngressEffectIntent::decode_v1)??;
        let key = normalized.semantic_key();
        if let Some(previous) = canonical.insert(key, normalized.clone()) {
            if previous != normalized {
                return Err(IngressUowError::EffectIntentConflict);
            }
        }
    }
    Ok(canonical.into_values().collect())
}

const INTENT_MESSAGE_EXISTS_SQL: &str = "SELECT 1 FROM ingress_messages WHERE message_key = ?";
const LOAD_EFFECTS_SQL: &str = "SELECT kind, semantic_identity_hash, CAST(effect_ordinal AS TEXT), payload_version, payload FROM ingress_effect_intents WHERE message_key = ? ORDER BY effect_ordinal";

async fn load_effects(
    transaction: &mut Transaction<'_>,
    message_key: MessageKey,
) -> Result<Vec<RecordedEffect>, IngressUowError> {
    let mut rows = transaction
        .query(
            LOAD_EFFECTS_SQL,
            crate::db_params![message_key.to_storage().to_string()],
        )
        .await?;
    let mut recorded = Vec::new();
    while let Some(row) = rows.next().await? {
        recorded.push(decode_effect(&row)?);
    }
    Ok(recorded)
}

/// [`load_effects`] inside a synchronous write closure.
fn load_effects_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message_key: MessageKey,
) -> Result<Vec<RecordedEffect>, IngressUowError> {
    let mut rows = tx.query(
        LOAD_EFFECTS_SQL,
        crate::db_params![message_key.to_storage().to_string()],
    )?;
    let mut recorded = Vec::new();
    while let Some(row) = rows.next_row() {
        recorded.push(decode_effect(&row)?);
    }
    Ok(recorded)
}

fn decode_effect(row: &Row) -> Result<RecordedEffect, IngressUowError> {
    let kind =
        i32::try_from(row.get::<i64>(0)?).map_err(|_| IngressUowError::EffectIntentConflict)?;
    let hash: Vec<u8> = row.get(1)?;
    let ordinal: String = row.get(2)?;
    let version: i64 = row.get(3)?;
    let payload: Vec<u8> = row.get(4)?;
    if version != 1 {
        return Err(IngressUowError::EffectIntentConflict);
    }
    let intent = IngressEffectIntent::decode_v1(kind, &payload)?;
    if hash.as_slice() != semantic_identity_hash(&intent) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(RecordedEffect {
        ordinal: ordinal
            .parse()
            .map_err(|_| IngressUowError::EffectIntentConflict)?,
        intent,
    })
}

fn compare_effects<'a>(
    recorded: &[RecordedEffect],
    planned: &'a [IngressEffectIntent],
    existing_authority: bool,
) -> (ReconcileVerdict, Vec<&'a IngressEffectIntent>) {
    let mut omissions = Vec::new();
    let mut divergent = BTreeSet::new();
    for intent in planned {
        let authority = intent.authority_key();
        let matches = recorded
            .iter()
            .filter(|row| row.intent.authority_key() == authority)
            .collect::<Vec<_>>();
        if matches.is_empty() {
            // A planned effect under a new authority that reuses a recorded
            // semantic identity is a contradiction: the same immutable identity
            // cannot be claimed by two assigning authorities. Surfacing it here
            // keeps the insert below from failing on the identity primary key.
            if let Some(same_identity) = recorded
                .iter()
                .find(|row| row.intent.semantic_key() == intent.semantic_key())
            {
                return (
                    ReconcileVerdict::Contradiction {
                        kind: intent.kind(),
                        recorded: same_identity.intent.semantic_key(),
                        planned: intent.semantic_key(),
                    },
                    Vec::new(),
                );
            }
            // Two proposed archive identities under one authority are contradictory
            // even on a first commit, before any row has been inserted.
            if intent.kind() == IngressEffectKind::ArchiveAuthoritative {
                if let Some(other) = planned
                    .iter()
                    .find(|other| other.authority_key() == authority && *other != intent)
                {
                    return (
                        ReconcileVerdict::Contradiction {
                            kind: intent.kind(),
                            recorded: other.semantic_key(),
                            planned: intent.semantic_key(),
                        },
                        Vec::new(),
                    );
                }
            }
            // Replays cannot invent obligations for an empty acceptance or
            // add observers and carbon audiences from current policy. A remote
            // room owner may still establish its authority on first acceptance.
            if (existing_authority && recorded.is_empty())
                || (!recorded.is_empty()
                    && (notification_candidate_has_recorded_recovery(recorded, intent)
                        || matches!(
                            intent,
                            IngressEffectIntent::RelayCarbons { .. }
                                | IngressEffectIntent::Carbons { .. }
                        )
                        || matches!(intent, IngressEffectIntent::RoomObserver { room, plugin, .. }
                        if !room_observer_authority_pending(recorded, room, plugin))
                        || !inbox_omission_is_recorded_audience(recorded, intent, planned)))
            {
                divergent.insert(intent.kind());
            } else {
                omissions.push(intent);
            }
        } else if !matches
            .iter()
            .any(|row| super::archive_ordinal::archive_intent_matches(&row.intent, intent))
        {
            if intent.kind() == IngressEffectKind::ArchiveAuthoritative {
                return (
                    ReconcileVerdict::Contradiction {
                        kind: intent.kind(),
                        recorded: matches[0].intent.semantic_key(),
                        planned: intent.semantic_key(),
                    },
                    Vec::new(),
                );
            }
            divergent.insert(intent.kind());
        }
    }
    for row in recorded {
        if !planned
            .iter()
            .any(|intent| super::archive_ordinal::archive_intent_matches(&row.intent, intent))
        {
            divergent.insert(row.intent.kind());
        }
    }
    let verdict = if recorded.is_empty() && !existing_authority {
        ReconcileVerdict::FirstCommit
    } else if !divergent.is_empty() {
        ReconcileVerdict::Divergent {
            kinds: divergent.into_iter().collect(),
        }
    } else if !omissions.is_empty() {
        ReconcileVerdict::Repaired {
            inserted: omissions
                .iter()
                .map(|intent| intent.semantic_key())
                .collect(),
        }
    } else {
        ReconcileVerdict::Consistent
    };
    (verdict, omissions)
}

fn notification_candidate_has_recorded_recovery(
    recorded: &[RecordedEffect],
    planned: &IngressEffectIntent,
) -> bool {
    let IngressEffectIntent::NotificationActivityPreview {
        owner,
        mutation:
            waddle_xmpp::ingress::NotificationActivityMutation::NotificationCandidate {
                conversation,
                archive_stanza_id,
                ..
            },
    } = planned
    else {
        return false;
    };
    // Recovery owns this frozen decision, including a deferred decision later
    // settled by the sweep. Fresh policy cannot add a candidate obligation.
    recorded.iter().any(|row| {
        matches!(&row.intent, IngressEffectIntent::GroupchatNotificationRecovery { mutation }
            if &mutation.recipient == owner
                && &mutation.room == conversation
                && &mutation.archive_stanza_id == archive_stanza_id)
    })
}

fn room_observer_authority_pending(
    recorded: &[RecordedEffect],
    target_room: &BareJid,
    target_plugin: &waddle_extensions::PluginId,
) -> bool {
    let mut recorded_plugins = recorded.iter().filter_map(|row| match &row.intent {
        IngressEffectIntent::RoomObserver { room, plugin, .. } if room == target_room => {
            Some(plugin)
        }
        _ => None,
    });
    room_authority_pending(recorded, target_room)
        && recorded_plugins.next().is_none_or(|plugin| {
            plugin == target_plugin && recorded_plugins.all(|other| other == plugin)
        })
}

fn room_authority_pending(recorded: &[RecordedEffect], target_room: &BareJid) -> bool {
    recorded.iter().any(|row| {
        matches!(&row.intent,
        IngressEffectIntent::DispatchToRoomRemote { room, .. } if room == target_room)
    }) && !recorded.iter().any(|row| {
        matches!(&row.intent,
            IngressEffectIntent::ArchiveAuthoritative { archive, .. } if archive == target_room)
    })
}

/// A later room snapshot cannot turn a newly joined member into an original
/// recipient. Repair inbox obligations only within the committed authority and
/// audience. Remote owner first acceptance introduces a new room authority.
fn inbox_omission_is_recorded_audience(
    recorded: &[RecordedEffect],
    planned: &IngressEffectIntent,
    planned_intents: &[IngressEffectIntent],
) -> bool {
    use waddle_xmpp::ingress::EffectAuthorityKey;
    // Inbox pushes have their own RouteDirect identity. They cannot add a
    // recipient whose associated projection was rejected as audience growth.
    if let IngressEffectIntent::RouteDirect { recipient, .. } = planned {
        return planned_intents.iter().all(|intent| match intent {
            IngressEffectIntent::InboxProject { owner, .. } if owner == recipient => {
                inbox_omission_is_recorded_audience(recorded, intent, planned_intents)
            }
            _ => true,
        });
    }
    let (owner, partner) = match planned.authority_key() {
        EffectAuthorityKey::Inbox { owner, partner, .. } => (owner, partner),
        EffectAuthorityKey::Recovery {
            recipient, room, ..
        } => (recipient, room),
        EffectAuthorityKey::Conversation {
            owner,
            conversation,
        } if recorded.iter().any(|row| {
            matches!(&row.intent,
                IngressEffectIntent::RouteMucGroupchat { room, .. } if room == &conversation)
        }) =>
        {
            (owner, conversation)
        }
        _ => return true,
    };
    // A relayed owner is accepting the room authority for the first time, not
    // replanning an already committed room audience.
    if room_authority_pending(recorded, &partner) {
        return true;
    }
    let has_inbox_authority = recorded.iter().any(|row| {
        matches!(row.intent.authority_key(), EffectAuthorityKey::Inbox { partner: recorded_partner, .. }
            if recorded_partner == partner)
    });
    let owner_in_audience = recorded.iter().any(|row| match &row.intent {
        IngressEffectIntent::RouteMucGroupchat {
            room, occupants, ..
        } => room == &partner && occupants.iter().any(|occupant| occupant.to_bare() == owner),
        IngressEffectIntent::InboxProject { .. } => matches!(
            row.intent.authority_key(),
            EffectAuthorityKey::Inbox { owner: recorded_owner, partner: recorded_partner, .. }
                if recorded_owner == owner && recorded_partner == partner
        ),
        _ => false,
    });
    has_inbox_authority && owner_in_audience
}

const INSERT_EFFECT_SQL: &str = "INSERT INTO ingress_effect_intents (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) VALUES (?, ?, ?, ?, 1, ?)";

fn insert_effect_params(
    message_key: MessageKey,
    ordinal: u64,
    intent: &IngressEffectIntent,
) -> Result<Vec<crate::db::Value>, IngressUowError> {
    let (kind, payload) = intent.with_encoded_v1(|kind, payload| (kind, payload.to_vec()))?;
    Ok(crate::db_params![
        message_key.to_storage().to_string(),
        ordinal.to_string(),
        i64::from(kind),
        semantic_identity_hash(intent).to_vec(),
        payload
    ])
}

#[cfg(any(test, feature = "test-support"))]
async fn insert_effect(
    transaction: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    ordinal: u64,
    intent: &IngressEffectIntent,
) -> Result<(), IngressUowError> {
    transaction
        .execute(
            INSERT_EFFECT_SQL,
            insert_effect_params(message_key, ordinal, intent)?,
        )
        .await?;
    Ok(())
}

/// [`insert_effect`] inside a synchronous write closure.
fn insert_effect_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message_key: MessageKey,
    ordinal: u64,
    intent: &IngressEffectIntent,
) -> Result<(), IngressUowError> {
    tx.execute(
        INSERT_EFFECT_SQL,
        insert_effect_params(message_key, ordinal, intent)?,
    )?;
    Ok(())
}

fn semantic_identity_hash(intent: &IngressEffectIntent) -> [u8; 32] {
    let identity = intent.semantic_key().storage_identity();
    Sha256::digest(identity.as_bytes()).into()
}

/// Result of checking a persisted authenticated principal under a share lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrincipalAssertion {
    Asserted,
    PrincipalAssertionFailed,
}

/// Repository for the durable authority check of an authenticated principal.
#[derive(Debug, Default, Clone, Copy)]
pub struct PrincipalRepository;

impl PrincipalRepository {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn assert_principal(
        transaction: &mut IngressUowTransaction<'_>,
        principal: &AuthenticatedPrincipalRef,
    ) -> Result<PrincipalAssertion, IngressUowError> {
        let tx = transaction.transaction_mut();
        let mut rows = tx
            .query(ASSERT_PRINCIPAL_SQL, principal_params(principal)?)
            .await?;
        principal_assertion(rows.next().await?)
    }

    /// [`Self::assert_principal`] inside a synchronous write closure.
    pub fn assert_principal_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        principal: &AuthenticatedPrincipalRef,
    ) -> Result<PrincipalAssertion, IngressUowError> {
        principal_assertion(tx.query_one(ASSERT_PRINCIPAL_SQL, principal_params(principal)?)?)
    }
}

const ASSERT_PRINCIPAL_SQL: &str = "SELECT expires_at FROM sessions WHERE user_jid = ? AND auth_context_id = ? AND auth_context_version = ? AND principal_auth_epoch = ?";

fn principal_params(
    principal: &AuthenticatedPrincipalRef,
) -> Result<Vec<crate::db::Value>, IngressUowError> {
    Ok(crate::db_params![
        principal.bare_jid().to_string(),
        principal.auth_context_id().as_uuid().to_string(),
        i64::try_from(principal.auth_context_version().get())
            .map_err(|_| IngressUowError::PrincipalReferenceOutOfRange)?,
        i64::try_from(principal.auth_epoch().get())
            .map_err(|_| IngressUowError::PrincipalReferenceOutOfRange)?,
    ])
}

/// Decide the assertion from the session row the principal names: no row, or
/// a row that has expired, fails it.
fn principal_assertion(row: Option<Row>) -> Result<PrincipalAssertion, IngressUowError> {
    let Some(row) = row else {
        return Ok(PrincipalAssertion::PrincipalAssertionFailed);
    };
    let expires_at: Option<String> = row.get(0)?;
    let expired = expires_at
        .map(|raw| {
            DateTime::parse_from_rfc3339(&raw)
                .map(|expires_at| Utc::now() >= expires_at.with_timezone(&Utc))
                .map_err(|_| IngressUowError::InvalidStoredPrincipalExpiry)
        })
        .transpose()?
        .unwrap_or(false);
    Ok(if expired {
        PrincipalAssertion::PrincipalAssertionFailed
    } else {
        PrincipalAssertion::Asserted
    })
}

/// Repository for durable delivery/effect identities.
#[derive(Debug, Default, Clone, Copy)]
pub struct DeliveryEffectRepository;

impl DeliveryEffectRepository {
    /// Bind a host-owned key to the persisted effect/target authority.
    pub async fn bind_effect(
        transaction: &mut IngressUowTransaction<'_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<super::EffectDeliveryBinding, IngressUowError> {
        super::EffectDescendantRepository::bind_effect(transaction, message_key, effect).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn record(
        transaction: &mut IngressUowTransaction<'_>,
        delivery_key: DeliveryKey,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressUowError> {
        let tx = transaction.transaction_mut();
        ingress_substrate::record_delivery_in_prepared_transaction(tx, delivery_key, message_key)
            .await
            .map_err(Into::into)
    }

    /// [`Self::record`] inside a synchronous write closure.
    pub(crate) fn record_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        delivery_key: DeliveryKey,
        message_key: MessageKey,
    ) -> Result<MessageWriteOutcome, IngressUowError> {
        ingress_substrate::record_delivery_in_write(tx, delivery_key, message_key)
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn lookup(
        transaction: &mut IngressUowTransaction<'_>,
        delivery_key: DeliveryKey,
    ) -> Result<Option<MessageKey>, IngressUowError> {
        lookup_message_key(
            transaction,
            LOOKUP_DELIVERY_SQL,
            crate::db_params![delivery_key.to_storage().to_string()],
        )
        .await
    }

    /// [`Self::lookup`] inside a synchronous write closure.
    pub(crate) fn lookup_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        delivery_key: DeliveryKey,
    ) -> Result<Option<MessageKey>, IngressUowError> {
        tx.query_one(
            LOOKUP_DELIVERY_SQL,
            crate::db_params![delivery_key.to_storage().to_string()],
        )?
        .map(decode_message_key)
        .transpose()
    }

    /// [`Self::bind_effect`] inside a synchronous write closure.
    pub(crate) fn bind_effect_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: MessageKey,
        effect: &IngressEffectKey,
    ) -> Result<super::EffectDeliveryBinding, IngressUowError> {
        super::EffectDescendantRepository::bind_effect_in_write(tx, message_key, effect)
    }
}

const LOOKUP_DELIVERY_SQL: &str =
    "SELECT message_key FROM ingress_deliveries WHERE delivery_key = ?";

#[cfg(test)]
#[path = "reconciliation_authority_tests.rs"]
mod reconciliation_authority_tests;

#[cfg(any(test, feature = "test-support"))]
async fn lookup_message_key(
    transaction: &mut IngressUowTransaction<'_>,
    sql: &str,
    params: impl crate::db::IntoParams,
) -> Result<Option<MessageKey>, IngressUowError> {
    let sqlite_sql = sql
        .replace("::text", "")
        .replace("::uuid", "")
        .replace("::numeric", "");
    let sql = sqlite_sql.as_str();
    let mut rows = transaction.transaction_mut().query(sql, params).await?;
    rows.next().await?.map(decode_message_key).transpose()
}

fn decode_message_key(row: Row) -> Result<MessageKey, IngressUowError> {
    let stored: String = row.get(0)?;
    stored
        .parse::<Uuid>()
        .map(MessageKey::from_storage)
        .map_err(|_| ingress_substrate::IngressSubstrateError::InvalidStoredMessageKey.into())
}
