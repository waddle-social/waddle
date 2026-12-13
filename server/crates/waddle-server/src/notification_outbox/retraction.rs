//! XEP-0424 / XEP-0425: a retracted or moderated message must not reach a
//! push provider.
//!
//! When a message is tombstoned, every notification still pending for it is
//! cancelled with the typed [`SuppressedReason::MessageRetracted`]:
//!
//! - a candidate not yet drained is closed like a T1 suppression;
//! - every candidate of the message records `retracted_at_ms` and loses its
//!   frozen text; a reason it was already suppressed for is kept;
//! - a job of the message that the push service cannot hold yet loses its
//!   summary text and any frozen payload, so the next publish freezes a new
//!   one without the text;
//! - at publish, a job all of whose messages are marked is dropped instead of
//!   published. A job that also summarises live messages still goes out,
//!   without `last-message-body`. The publisher reads these marks in the
//!   same transaction that freezes the item and enters queue custody.
//!
//! A job the push service may already hold (`queue_acceptance_may_exist`)
//! keeps its frozen payload: the retry must repeat the accepted item.
//!
//! Call candidates are left alone: a retracted call invite is what creates
//! the missed-call notification.

use crate::db::{DatabaseError, WriteTransaction};
use jid::BareJid;
use waddle_xmpp_core::xep0359::StanzaId;

use super::candidate_persistence::{
    lock_candidate_ancestry_in_write, mark_candidate_outboxed_in_write,
    settle_candidate_ancestry_in_write, CANDIDATE_COLUMNS_SQL,
};
use super::types::{STATUS_IN_PROGRESS, STATUS_QUEUED};
use super::{
    decode_candidate, NotificationOutboxError, NotificationOutboxJobId, NotificationOutboxStore,
    SuppressedReason,
};

const MESSAGE_SQL: &str = "conversation_jid = ? AND stanza_id_by = ? AND stanza_id = ? \
     AND class NOT IN ('call', 'missed_call')";

impl NotificationOutboxStore {
    /// Cancel the notifications pending for the message archived as
    /// `archive_stanza_id` in `conversation` (the room, or the direct-message
    /// peer). Returns the number of candidates and jobs changed.
    pub async fn cancel_retracted_message(
        &self,
        conversation: &BareJid,
        archive_stanza_id: &StanzaId,
    ) -> Result<u64, NotificationOutboxError> {
        let reason = SuppressedReason::MessageRetracted;
        let identity = crate::db_params![
            conversation.to_string(),
            archive_stanza_id.by.to_string(),
            archive_stanza_id.id.clone()
        ];
        // Close pending work and mark every drained candidate in one write.
        // The publisher sees either the original approval or all the marks.
        let (changed, suppressed) = self
            .db
            .write(move |tx| {
                let now = crate::time::now_ms();
                let mut pending = tx.query(
                    &format!(
                        "SELECT {CANDIDATE_COLUMNS_SQL} FROM notification_candidates \
                     WHERE {MESSAGE_SQL} AND outboxed_at_ms IS NULL \
                       AND quarantined_at_ms IS NULL"
                    ),
                    identity.clone(),
                )?;
                let mut suppressed = 0;
                while let Some(row) = pending.next_row() {
                    // A malformed row is the drain's to quarantine.
                    let Ok(candidate) = decode_candidate(&row) else {
                        continue;
                    };
                    lock_candidate_ancestry_in_write(tx, &candidate)?;
                    if mark_candidate_outboxed_in_write(tx, &candidate, now)? > 0 {
                        settle_candidate_ancestry_in_write(tx, &candidate)?;
                        suppressed += 1;
                    }
                }
                let mut mark = crate::db_params![now];
                mark.extend(identity.clone());
                let mut changed = tx.execute(
                    &format!(
                        "UPDATE notification_outbox SET summary_body = NULL, \
                         approved_payload_xml = NULL, approved_publish_options_xml = NULL \
                     WHERE status IN ('{STATUS_QUEUED}', '{STATUS_IN_PROGRESS}') \
                       AND queue_acceptance_may_exist = 0 \
                       AND (summary_body IS NOT NULL OR approved_payload_xml IS NOT NULL) \
                       AND job_id IN (SELECT l.job_id FROM notification_outbox_lineage l \
                           JOIN notification_candidates c \
                             ON c.delivery_id = l.candidate_delivery_id \
                           WHERE {MESSAGE_SQL})"
                    ),
                    identity,
                )?;
                changed += tx.execute(
                    &format!(
                        "UPDATE notification_candidates \
                     SET suppressed_reason = COALESCE(suppressed_reason, '{}'), \
                         retracted_at_ms = COALESCE(retracted_at_ms, ?), \
                         last_message_body = NULL \
                     WHERE {MESSAGE_SQL} AND quarantined_at_ms IS NULL \
                       AND (retracted_at_ms IS NULL OR last_message_body IS NOT NULL)",
                        reason.as_db_value()
                    ),
                    mark,
                )?;
                Ok::<_, NotificationOutboxError>((changed, suppressed))
            })
            .await?;
        for _ in 0..suppressed {
            waddle_xmpp::telemetry::reliability::increment_push_suppressed(
                reason.telemetry_reason(),
            );
        }
        Ok(changed)
    }
}

/// Whether any, and whether every, message in the job was retracted.
/// A job whose candidates are no longer known publishes as before.
pub(crate) fn job_retracted_messages_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    job_id: &NotificationOutboxJobId,
) -> Result<(bool, bool), DatabaseError> {
    // The MAM write can commit before the cancellation effect, including
    // when the latter needs a retry. Check the candidate's archive authority
    // and ID together. A standalone push store may have no local MAM table.
    let has_archive = tx
        .query_one(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'mam_messages'",
            (),
        )?
        .is_some();
    let archive_check = if has_archive {
        " OR (c.class NOT IN ('call', 'missed_call') AND EXISTS (
            SELECT 1 FROM mam_messages m
            WHERE m.room_jid = c.stanza_id_by AND m.id = c.stanza_id
              AND json_extract(m.rich_payload, '$.payload.Tombstone') IS NOT NULL
        ))"
    } else {
        ""
    };
    let Some(row) = tx.query_one(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN c.retracted_at_ms IS NOT NULL {archive_check}
                 THEN 1 ELSE 0 END), 0)
             FROM notification_outbox_lineage l
             LEFT JOIN notification_candidates c ON c.delivery_id = l.candidate_delivery_id
             WHERE l.job_id = ?"
        ),
        crate::db_params![job_id.as_str()],
    )?
    else {
        return Ok((false, false));
    };
    let (total, retracted) = (row.get::<i64>(0)?, row.get::<i64>(1)?);
    Ok((retracted > 0, total > 0 && total == retracted))
}
