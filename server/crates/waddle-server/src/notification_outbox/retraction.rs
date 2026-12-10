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
//!   without `last-message-body`; this is read again right before the item
//!   is built, for a job claimed before the retraction.
//!
//! A job the push service may already hold (`queue_acceptance_may_exist`)
//! keeps its frozen payload: the retry must repeat the accepted item.
//!
//! Call candidates are left alone: a retracted call invite is what creates
//! the missed-call notification.

use jid::BareJid;
use waddle_xmpp_core::xep0359::StanzaId;

use super::candidate_persistence::CANDIDATE_COLUMNS_SQL;
use super::types::{STATUS_IN_PROGRESS, STATUS_QUEUED};
use super::{
    decode_candidate, NotificationOutboxError, NotificationOutboxJob, NotificationOutboxStore,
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
        let params = || {
            crate::db_params![
                conversation.to_string(),
                archive_stanza_id.by.to_string(),
                archive_stanza_id.id.clone()
            ]
        };
        let mut changed = 0;
        let mut rows = self
            .query(
                &format!(
                    "SELECT {CANDIDATE_COLUMNS_SQL} FROM notification_candidates \
                     WHERE {MESSAGE_SQL} AND outboxed_at_ms IS NULL \
                       AND quarantined_at_ms IS NULL"
                ),
                params(),
            )
            .await?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next().await? {
            // A malformed row is the drain's to quarantine.
            pending.extend(decode_candidate(&row).ok());
        }
        for candidate in &pending {
            if self
                .persist_suppressed_candidate(candidate, reason, crate::time::now_ms())
                .await?
            {
                changed += 1;
                waddle_xmpp::telemetry::reliability::increment_push_suppressed(
                    reason.telemetry_reason(),
                );
            }
        }
        // A claimed job is scrubbed too: its worker reads the marks again
        // before it builds the item.
        changed += self
            .execute(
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
                params(),
            )
            .await?;
        let mut mark = crate::db_params![crate::time::now_ms()];
        mark.extend(params());
        changed += self
            .execute(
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
            )
            .await?;
        Ok(changed)
    }

    /// Whether any, and whether every, message `job` summarises was
    /// retracted. A job whose candidates are no longer known has none: it
    /// publishes as before.
    pub(super) async fn job_retracted_messages(
        &self,
        job: &NotificationOutboxJob,
    ) -> Result<(bool, bool), NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN c.retracted_at_ms IS NOT NULL \
                     THEN 1 ELSE 0 END), 0) \
                 FROM notification_outbox_lineage l \
                 LEFT JOIN notification_candidates c \
                   ON c.delivery_id = l.candidate_delivery_id \
                 WHERE l.job_id = ?",
                crate::db_params![job.job_id.as_str()],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok((false, false));
        };
        let (total, retracted) = (row.get::<i64>(0)?, row.get::<i64>(1)?);
        Ok((retracted > 0, total > 0 && total == retracted))
    }
}

impl NotificationOutboxJob {
    /// This job without the text it was claimed with: no summary body, and
    /// no frozen payload unless the push service may already hold it.
    pub(super) fn without_retracted_text(&self) -> Self {
        let mut job = self.clone();
        job.rich_summary.body = None;
        if !job.queue_acceptance_may_exist {
            job.approved_payload = None;
        }
        job
    }
}
