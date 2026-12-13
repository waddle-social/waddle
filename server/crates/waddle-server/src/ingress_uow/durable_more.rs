//! Additional plan-mode projections composed into the ingress transaction.
#[cfg(any(test, feature = "test-support"))]
use super::IngressUowTransaction;
use super::{InboxRepository, IngressUowError, MamArchiveRepository};
use crate::db::Row;
use crate::db::WriteTransaction;
use jid::BareJid;
use waddle_xmpp::inbox::{ConversationKind, InboxEntry, ReadThrough};
use waddle_xmpp::ingress::{InboxProjectionMutation, MessageKey};
use waddle_xmpp::mam::{
    correction_payload_like_pattern, ArchivedRichMessage, ArchivedRichPayload, ArchivedTombstone,
    CorrectionScope,
};
use waddle_xmpp_core::mam::ThreadId;
use waddle_xmpp_core::xep0359::StanzaId;

/// The write a call-thread projection mutation asks for.
enum CallThreadWrite {
    Anchor(InboxEntry),
    Ended(Vec<crate::db::Value>),
}

const CALL_THREAD_ENDED_SQL: &str = "UPDATE inbox_entries SET call_ended_at = ?, call_duration = ? WHERE user_jid = ? AND partner_jid = ? AND thread_id = ? AND kind = 'direct' AND call_thread_kind = 'dm' AND call_thread_media IS NOT NULL";

fn call_thread_write(
    owner: &BareJid,
    mutation: &InboxProjectionMutation,
) -> Result<CallThreadWrite, IngressUowError> {
    match mutation {
        InboxProjectionMutation::DirectCallThreadAnchor {
            peer,
            thread_id,
            archive_stanza_id,
            media,
            last_updated,
        } => Ok(CallThreadWrite::Anchor(
            InboxEntry::new(
                peer.clone(),
                ConversationKind::Direct,
                archive_stanza_id.id.clone(),
                *last_updated,
            )
            .with_thread(thread_id.as_str())
            .with_call_thread(waddle_xmpp::xep::CallThreadKind::Dm, *media),
        )),
        InboxProjectionMutation::DirectCallThreadEnded {
            peer,
            thread_id,
            ended,
            duration,
        } => Ok(CallThreadWrite::Ended(crate::db_params![
            ended.timestamp(),
            duration.as_str().to_owned(),
            owner.to_string(),
            peer.to_string(),
            thread_id.as_str().to_owned()
        ])),
        _ => Err(IngressUowError::UnsupportedInboxProjection),
    }
}

impl InboxRepository {
    /// Apply this message's chat-marker read cursor once; retries return the
    /// current row.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn mark_read(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        owner: &BareJid,
        channel: &BareJid,
        thread: Option<&ThreadId>,
        through: ReadThrough,
    ) -> Result<Option<InboxEntry>, IngressUowError> {
        if Self::record_projection(tx, key, owner, channel, thread).await? {
            Ok(crate::inbox::mark_read_through_in_transaction(
                tx.transaction_mut(),
                owner,
                channel,
                thread,
                through,
            )
            .await?)
        } else {
            Ok(
                crate::inbox::find_in_transaction(tx.transaction_mut(), owner, channel, thread)
                    .await?,
            )
        }
    }

    /// [`Self::mark_read`] inside a synchronous write closure.
    pub(crate) fn mark_read_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        owner: &BareJid,
        channel: &BareJid,
        thread: Option<&ThreadId>,
        through: ReadThrough,
    ) -> Result<Option<InboxEntry>, IngressUowError> {
        if Self::record_projection_in_write(tx, key, owner, channel, thread)? {
            Ok(crate::inbox::mark_read_through_in_write(
                tx, owner, channel, thread, through,
            )?)
        } else {
            Ok(crate::inbox::find_in_write(tx, owner, channel, thread)?)
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn apply_call_thread(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        owner: &BareJid,
        mutation: &InboxProjectionMutation,
    ) -> Result<(), IngressUowError> {
        match call_thread_write(owner, mutation)? {
            CallThreadWrite::Anchor(entry) => {
                Self::apply_once(tx, key, owner, entry, false).await?;
            }
            CallThreadWrite::Ended(params) => {
                tx.transaction_mut()
                    .execute(CALL_THREAD_ENDED_SQL, params)
                    .await?;
            }
        }
        Ok(())
    }

    /// [`Self::apply_call_thread`] inside a synchronous write closure.
    pub(crate) fn apply_call_thread_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        owner: &BareJid,
        mutation: &InboxProjectionMutation,
    ) -> Result<(), IngressUowError> {
        match call_thread_write(owner, mutation)? {
            CallThreadWrite::Anchor(entry) => {
                Self::apply_once_in_write(tx, key, owner, entry, false)?;
            }
            CallThreadWrite::Ended(params) => {
                tx.execute(CALL_THREAD_ENDED_SQL, params)?;
            }
        }
        Ok(())
    }
}

/// A sender retraction must not replace an already terminal moderation
/// tombstone. Lock before decoding so a concurrent moderator cannot change the
/// payload between this check and the update.
const TOMBSTONE_TARGET_SQL: &str = "SELECT rich_payload, from_jid, message_type, stanza_id, origin_id FROM mam_messages WHERE room_jid = ? AND id = ?";
// As in MAM storage's tombstone_update, thread_id is a private room lookup key.
// The MAM decoder suppresses it on all tombstone reads.
const TOMBSTONE_UPDATE_SQL: &str = "UPDATE mam_messages SET body = NULL, stanza_xml = NULL,
    thread_id = CASE WHEN message_type = 'groupchat' THEN COALESCE(thread_id, reply_to_id) END,
    parent_thread_id = NULL, reply_to_id = NULL, reply_to_jid = NULL, rich_payload = ?
    WHERE room_jid = ? AND id = ?";
const CORRECTION_CANDIDATES_SQL: &str = "SELECT id, from_jid, rich_payload FROM mam_messages WHERE room_jid = ? AND id <> ? AND rich_payload LIKE ? ESCAPE '\\' ORDER BY archive_seq ASC";

/// The archived original a tombstone replaces.
struct TombstoneTarget {
    current: Option<ArchivedRichMessage>,
    author: String,
    message_type: String,
    wire_id: Option<String>,
    origin_id: Option<String>,
}

fn decode_rich(payload: Option<&str>) -> Result<Option<ArchivedRichMessage>, IngressUowError> {
    payload
        .map(serde_json::from_str::<ArchivedRichMessage>)
        .transpose()
        .map_err(|_| IngressUowError::InvalidArchiveRichPayload)
}

fn decode_tombstone_target(row: &Row) -> Result<TombstoneTarget, IngressUowError> {
    let stored: Option<String> = row.get(0)?;
    let author = row.get(1)?;
    let message_type = row.get(2)?;
    let wire_id = row.get(3)?;
    let origin_id = row.get(4)?;
    Ok(TombstoneTarget {
        current: decode_rich(stored.as_deref())?,
        author,
        message_type,
        wire_id,
        origin_id,
    })
}

fn encode_tombstone(rich: &ArchivedRichMessage) -> Result<String, IngressUowError> {
    serde_json::to_string(rich).map_err(|_| IngressUowError::TombstonePayloadEncoding)
}

impl TombstoneTarget {
    /// The payload that replaces the original, or `None` when it is already
    /// terminal.
    fn replacement(
        &self,
        tombstone: &ArchivedTombstone,
    ) -> Result<Option<String>, IngressUowError> {
        if self
            .current
            .as_ref()
            .is_some_and(ArchivedRichMessage::is_tombstoned)
        {
            return Ok(None);
        }
        encode_tombstone(&ArchivedRichMessage {
            payload: Some(ArchivedRichPayload::Tombstone(tombstone.clone())),
            reply: None,
            references: Vec::new(),
            mentions: Vec::new(),
            subjects: Default::default(),
            // XEP-0424: the tombstone keeps the original author's occupant-id.
            occupant_id: self
                .current
                .as_ref()
                .and_then(|current| current.occupant_id.clone()),
            muc_sender: None,
        })
        .map(Some)
    }

    /// XEP-0424 §Tombstones: the original's XEP-0308 corrections are replaced
    /// in the same transaction, keeping their `<replace/>`.
    fn correction_scope(&self) -> Option<CorrectionScope> {
        CorrectionScope::new(
            &self.author,
            self.message_type == "groupchat",
            self.wire_id.as_deref(),
            self.origin_id.as_deref(),
        )
    }
}

fn correction_candidate(
    row: &Row,
) -> Result<(String, String, Option<ArchivedRichMessage>), IngressUowError> {
    let payload: Option<String> = row.get(2)?;
    Ok((row.get(0)?, row.get(1)?, decode_rich(payload.as_deref())?))
}

/// The `(row id, payload)` updates that turn each live correction into a
/// tombstone.
fn correction_updates(
    scope: &CorrectionScope,
    candidates: &[(String, String, Option<ArchivedRichMessage>)],
    tombstone: &ArchivedTombstone,
) -> Result<Vec<(String, String)>, IngressUowError> {
    scope
        .replacements(
            candidates
                .iter()
                .map(|(id, from, rich)| (id.clone(), from.clone(), rich.as_ref())),
            tombstone,
        )
        .into_iter()
        .map(|(id, replacement)| {
            let occupant_id = candidates
                .iter()
                .find(|(candidate, _, _)| *candidate == id)
                .and_then(|(_, _, rich)| rich.as_ref())
                .and_then(|rich| rich.occupant_id.clone());
            encode_tombstone(&ArchivedRichMessage {
                payload: Some(ArchivedRichPayload::Tombstone(replacement)),
                occupant_id,
                ..ArchivedRichMessage::default()
            })
            .map(|encoded| (id, encoded))
        })
        .collect()
}

impl MamArchiveRepository {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn replace_with_tombstone(
        tx: &mut IngressUowTransaction<'_>,
        archive: &BareJid,
        target: &StanzaId,
        tombstone: &ArchivedTombstone,
    ) -> Result<(), IngressUowError> {
        let mut rows = tx
            .transaction_mut()
            .query(
                TOMBSTONE_TARGET_SQL,
                crate::db_params![archive.to_string(), target.id.clone()],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(());
        };
        let original = decode_tombstone_target(&row)?;
        drop(rows);
        let Some(encoded) = original.replacement(tombstone)? else {
            return Ok(());
        };
        tx.transaction_mut()
            .execute(
                TOMBSTONE_UPDATE_SQL,
                crate::db_params![encoded, archive.to_string(), target.id.clone()],
            )
            .await?;
        let Some(scope) = original.correction_scope() else {
            return Ok(());
        };
        let mut candidates = Vec::new();
        for reference in scope.reference_ids() {
            let mut rows = tx
                .transaction_mut()
                .query(
                    CORRECTION_CANDIDATES_SQL,
                    crate::db_params![
                        archive.to_string(),
                        target.id.clone(),
                        correction_payload_like_pattern(reference)
                    ],
                )
                .await?;
            while let Some(row) = rows.next().await? {
                candidates.push(correction_candidate(&row)?);
            }
        }
        for (id, encoded) in correction_updates(&scope, &candidates, tombstone)? {
            tx.transaction_mut()
                .execute(
                    TOMBSTONE_UPDATE_SQL,
                    crate::db_params![encoded, archive.to_string(), id],
                )
                .await?;
        }
        Ok(())
    }

    /// [`Self::replace_with_tombstone`] inside a synchronous write closure.
    pub(crate) fn replace_with_tombstone_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        archive: &BareJid,
        target: &StanzaId,
        tombstone: &ArchivedTombstone,
    ) -> Result<(), IngressUowError> {
        let Some(row) = tx.query_one(
            TOMBSTONE_TARGET_SQL,
            crate::db_params![archive.to_string(), target.id.clone()],
        )?
        else {
            return Ok(());
        };
        let original = decode_tombstone_target(&row)?;
        let Some(encoded) = original.replacement(tombstone)? else {
            return Ok(());
        };
        tx.execute(
            TOMBSTONE_UPDATE_SQL,
            crate::db_params![encoded, archive.to_string(), target.id.clone()],
        )?;
        let Some(scope) = original.correction_scope() else {
            return Ok(());
        };
        let mut candidates = Vec::new();
        for reference in scope.reference_ids() {
            let mut rows = tx.query(
                CORRECTION_CANDIDATES_SQL,
                crate::db_params![
                    archive.to_string(),
                    target.id.clone(),
                    correction_payload_like_pattern(reference)
                ],
            )?;
            while let Some(row) = rows.next_row() {
                candidates.push(correction_candidate(&row)?);
            }
        }
        for (id, encoded) in correction_updates(&scope, &candidates, tombstone)? {
            tx.execute(
                TOMBSTONE_UPDATE_SQL,
                crate::db_params![encoded, archive.to_string(), id],
            )?;
        }
        Ok(())
    }
}
