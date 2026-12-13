//! Fixed persistence operations for the live notification publisher.
//!
//! Each operation retains the original transaction boundary, database handle,
//! and admission lane. Shared transaction helpers run in their caller's transaction.

use super::publish::{
    policy_retry_delay_ms, record_failure_transition, retry_delay_ms, uncertain_retry_delay_ms,
    PublishFailure, PublishFailureClass, MAX_OUTBOX_ATTEMPTS,
};
use super::{
    decode_outbox_job, BareJid, DrainScope, Element, InboxStorage, NotificationClass,
    NotificationOutboxError, NotificationOutboxJob, NotificationOutboxStatus,
    NotificationOutboxStore, PubSubItem, Row, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_PUBLISHED,
    STATUS_QUEUED,
};
use crate::db::WriteTransaction;
use crate::ingress_uow::EffectDescendantRepository;
use crate::push_service::CanonicalNotificationTerminalProof;
use waddle_xmpp::push::names::PushNames;

pub(super) enum PublicationDecision {
    ClaimLost,
    Retracted,
    Publish(Box<ApprovedPublication>),
}

pub(super) struct ApprovedPublication {
    pub(super) item: PubSubItem,
    pub(super) publish_options: Option<Element>,
    pub(super) prior_acceptance_may_exist: bool,
}

pub(super) struct PublisherTransition {
    pub(super) changed: u64,
    pub(super) uncertain: bool,
}

pub(super) struct PublisherRetryTransition {
    pub(super) terminal: bool,
    pub(super) uncertain: bool,
}

impl NotificationOutboxStore {
    pub async fn pending_outbox_jobs(
        &self,
    ) -> Result<Vec<NotificationOutboxJob>, NotificationOutboxError> {
        let mut rows = self
            .query(
                r#"
                SELECT job_id,
                       recipient_bare_jid,
                       push_service_jid,
                       node,
                       conversation_jid,
                       sender_jid,
                       sender_jids,
                       thread_id,
                       class,
                       message_count,
                       context_xml,
                       status,
                       attempt_count,
                       policy_error_count,
                       claim_token,
                       summary_sender_jid,
                       summary_body,
                       approved_payload_xml,
                       approved_publish_options_xml,
                       queue_acceptance_may_exist
                FROM notification_outbox
                WHERE status IN (?, ?)
                ORDER BY created_at_ms ASC, job_id ASC
                "#,
                crate::db_params![STATUS_QUEUED, STATUS_IN_PROGRESS],
            )
            .await?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next().await? {
            jobs.push(decode_outbox_job(&row)?);
        }
        Ok(jobs)
    }

    pub async fn mark_job_published(
        &self,
        job: &NotificationOutboxJob,
    ) -> Result<bool, NotificationOutboxError> {
        let now_ms = crate::time::now_ms();
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let affected = tx.execute(
                    r#"
            UPDATE notification_outbox
            SET status = ?,
                policy_error_count = 0,
                last_error = NULL,
                next_attempt_at_ms = NULL,
                claimed_at_ms = NULL,
                claim_token = NULL,
                updated_at_ms = ?,
                published_at_ms = ?
            WHERE job_id = ?
              AND status = ?
              AND claim_token = ?
            "#,
                    crate::db_params![
                        STATUS_PUBLISHED,
                        now_ms,
                        now_ms,
                        job_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_deref(),
                    ],
                )?;
                if affected > 0 {
                    crate::push_service::acknowledge_completed_outbox_in_write(
                        tx,
                        job_id.as_str(),
                    )?;
                }
                Ok(affected > 0)
            })
            .await
    }

    /// Check retractions, freeze the item and enter queue custody in one
    /// writer transaction. Whichever commits first (this or cancellation)
    /// determines whether the item may still change. No network I/O here.
    pub(super) async fn persist_queue_acceptance(
        &self,
        job: &NotificationOutboxJob,
        message_count: u32,
        names: Option<PushNames>,
        publish_options: Option<Element>,
    ) -> Result<PublicationDecision, NotificationOutboxError> {
        let mut job = job.clone();
        self.db
            .write(move |tx| {
                let Some(row) = tx.query_one(
                    "SELECT queue_acceptance_may_exist, approved_payload_xml, approved_publish_options_xml \
                     FROM notification_outbox WHERE job_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![job.job_id.as_str(), STATUS_IN_PROGRESS, job.claim_token.as_deref()],
                )? else {
                    return Ok(PublicationDecision::ClaimLost);
                };
                let prior_acceptance_may_exist = row.get::<i64>(0)? != 0;
                if prior_acceptance_may_exist && !job.queue_acceptance_may_exist {
                    // Only the first invocation may clear its own uncertainty.
                    return Ok(PublicationDecision::ClaimLost);
                }
                let (any_retracted, all_retracted) =
                    super::retraction::job_retracted_messages_in_write(tx, &job.job_id)?;
                if !prior_acceptance_may_exist && all_retracted {
                    return Ok(PublicationDecision::Retracted);
                }
                // A cancellation racing a definite queue refusal could not
                // erase an approval while custody was uncertain. Discard it
                // now, but always replay an uncertain delivery byte-for-byte.
                let scrub = any_retracted && !prior_acceptance_may_exist;
                let frozen = row.get::<Option<String>>(1)?.filter(|_| !scrub);
                let (payload, options) = if let Some(frozen) = frozen {
                    (frozen, row.get::<Option<String>>(2)?)
                } else {
                    job.approved_payload = None;
                    if any_retracted {
                        job.rich_summary.body = None;
                    }
                    let item = job.to_xep0357_pubsub_item_with_count(message_count, names.as_ref());
                    let payload = item.payload.as_ref().ok_or(NotificationOutboxError::InvalidApprovedPayload)?;
                    (String::from(payload), publish_options.as_ref().map(String::from))
                };
                let changed = tx.execute(
                    "UPDATE notification_outbox SET queue_acceptance_may_exist = 1, \
                         approved_payload_xml = ?, approved_publish_options_xml = ?, \
                         summary_body = CASE WHEN ? = 1 THEN NULL ELSE summary_body END \
                     WHERE job_id = ? AND status = ? AND claim_token = ? AND queue_acceptance_may_exist = ?",
                    crate::db_params![
                        payload.as_str(), options.as_deref(), i64::from(scrub),
                        job.job_id.as_str(), STATUS_IN_PROGRESS, job.claim_token.as_deref(),
                        i64::from(prior_acceptance_may_exist),
                    ],
                )?;
                if changed == 0 {
                    return Ok(PublicationDecision::ClaimLost);
                }
                let payload = payload.parse::<Element>()
                    .map_err(|_| NotificationOutboxError::InvalidApprovedPayload)?;
                let publish_options = options
                    .map(|raw| raw.parse::<Element>())
                    .transpose()
                    .map_err(|_| NotificationOutboxError::InvalidApprovedPayload)?;
                Ok(PublicationDecision::Publish(Box::new(ApprovedPublication {
                    item: PubSubItem::new(Some(job.job_id.as_str().to_string()), Some(payload)),
                    publish_options,
                    prior_acceptance_may_exist,
                })))
            })
            .await
    }

    pub(super) async fn persist_known_queue_refusal(
        &self,
        job: &NotificationOutboxJob,
        prior_acceptance_may_exist: bool,
    ) -> Result<(), NotificationOutboxError> {
        if !prior_acceptance_may_exist {
            self.execute(
                "UPDATE notification_outbox SET queue_acceptance_may_exist = 0 WHERE job_id = ? AND status = ? AND claim_token = ?",
                crate::db_params![job.job_id.as_str(), STATUS_IN_PROGRESS, job.claim_token.as_deref()],
            ).await?;
        }
        Ok(())
    }

    pub(super) async fn persist_claim_currency_check(
        &self,
        job: &NotificationOutboxJob,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                r#"
                SELECT 1
                FROM notification_outbox
                WHERE job_id = ?
                  AND status = ?
                  AND claim_token = ?
                LIMIT 1
                "#,
                crate::db_params![
                    job.job_id.as_str(),
                    STATUS_IN_PROGRESS,
                    job.claim_token.as_deref(),
                ],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    pub(super) async fn persist_claimed_job_suppression(
        &self,
        job: &NotificationOutboxJob,
    ) -> Result<bool, NotificationOutboxError> {
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let affected = tx.execute(
                    r#"
            DELETE FROM notification_outbox
            WHERE job_id = ?
              AND status = ?
              AND claim_token = ?
              AND queue_acceptance_may_exist = 0
            "#,
                    crate::db_params![job_id.as_str(), STATUS_IN_PROGRESS, claim_token.as_deref()],
                )?;
                if affected > 0 {
                    settle_outbox_if_unowned_in_write(tx, job_id.as_str())?;
                }
                Ok(affected > 0)
            })
            .await
    }

    pub(super) async fn persist_due_outbox_selection(
        &self,
        scope: DrainScope,
        batch_size: usize,
        now_ms: i64,
        stale_claimed_before_ms: i64,
    ) -> Result<Vec<NotificationOutboxJob>, NotificationOutboxError> {
        let mut rows = self
            .query(
                r#"
                SELECT job_id,
                       recipient_bare_jid,
                       push_service_jid,
                       node,
                       conversation_jid,
                       sender_jid,
                       sender_jids,
                       thread_id,
                       class,
                       message_count,
                       context_xml,
                       status,
                       attempt_count,
                       policy_error_count,
                       claim_token,
                       summary_sender_jid,
                       summary_body,
                       approved_payload_xml,
                       approved_publish_options_xml,
                       queue_acceptance_may_exist
                FROM notification_outbox
                WHERE ((
                    status = ?
                    AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?)
                ) OR (
                    status = ?
                    AND claimed_at_ms IS NOT NULL
                    AND claimed_at_ms <= ?
                ))
                  AND (? = 1 OR class = ?)
                ORDER BY created_at_ms ASC, job_id ASC
                LIMIT ?
                "#,
                crate::db_params![
                    STATUS_QUEUED,
                    now_ms,
                    STATUS_IN_PROGRESS,
                    stale_claimed_before_ms,
                    scope == DrainScope::All,
                    NotificationClass::Call.as_db_value(),
                    batch_size,
                ],
            )
            .await?;
        let mut selected = Vec::new();
        while let Some(row) = rows.next().await? {
            match decode_outbox_job(&row) {
                Ok(job) => selected.push(job),
                Err(_) => {
                    tracing::warn!(
                        "quarantining malformed XEP-0357 notification outbox job fail-closed"
                    );
                    self.mark_malformed_outbox_job_failed(&row, now_ms, stale_claimed_before_ms)
                        .await?;
                }
            }
        }

        Ok(selected)
    }

    pub(super) async fn persist_outbox_claim(
        &self,
        job: &NotificationOutboxJob,
        now_ms: i64,
        claim_token: String,
    ) -> Result<Option<NotificationOutboxJob>, NotificationOutboxError> {
        let affected = self
            .execute(
                r#"
                    UPDATE notification_outbox
                    SET status = ?,
                        claimed_at_ms = ?,
                        claim_token = ?,
                        updated_at_ms = ?
                    WHERE job_id = ?
                      AND status = ?
                      AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?)
                    "#,
                crate::db_params![
                    STATUS_IN_PROGRESS,
                    now_ms,
                    claim_token.as_str(),
                    now_ms,
                    job.job_id.as_str(),
                    STATUS_QUEUED,
                    now_ms,
                ],
            )
            .await?;
        if affected > 0 {
            // A coalescing transaction may have committed after the
            // candidate SELECT but before this claim won. Freeze the
            // current claimed row, never that earlier payload snapshot.
            let mut rows = self.query(
                    "SELECT job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, status, attempt_count, policy_error_count, claim_token, summary_sender_jid, summary_body, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist FROM notification_outbox WHERE job_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![job.job_id.as_str(), STATUS_IN_PROGRESS, claim_token],
                ).await?;
            if let Some(row) = rows.next().await? {
                return Ok(Some(decode_outbox_job(&row)?));
            }
        }
        Ok(None)
    }

    async fn mark_malformed_outbox_job_failed(
        &self,
        selected: &Row,
        now_ms: i64,
        stale_claimed_before_ms: i64,
    ) -> Result<(), NotificationOutboxError> {
        let job_id: String = selected.get(0)?;
        let selected_status: String = selected.get(11)?;
        let selected_token: Option<String> = selected.get(14)?;
        let id = job_id.clone();
        let failed = self
            .db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, &id)?;
                let Some(current) = tx.query_one(
                    "SELECT job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, status, attempt_count, policy_error_count, claim_token, summary_sender_jid, summary_body, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist, claimed_at_ms, next_attempt_at_ms FROM notification_outbox WHERE job_id = ?",
                    crate::db_params![id.as_str()],
                )?
                else {
                    return Ok(None);
                };
                let status: String = current.get(11)?;
                let token: Option<String> = current.get(14)?;
                let still_due = match status.as_str() {
                    STATUS_QUEUED => current
                        .get::<Option<i64>>(21)?
                        .is_none_or(|next| next <= now_ms),
                    STATUS_IN_PROGRESS => current
                        .get::<Option<i64>>(20)?
                        .is_some_and(|claimed| claimed <= stale_claimed_before_ms),
                    _ => false,
                };
                if status != selected_status || token != selected_token || !still_due {
                    return Ok(None);
                }
                let error = match decode_outbox_job(&current) {
                    Ok(_) => return Ok(None),
                    Err(error) => error,
                };
                tracing::warn!(%error, "malformed notification outbox job");
                let uncertain = current.get::<i64>(19)? != 0;
                // Any parent discovered after acquiring the child lock is taken NOWAIT.
                // A conflicting late attachment aborts this disposition without settling.
                if let Ok(parsed) = uuid::Uuid::parse_str(&id) {
                    EffectDescendantRepository::lock_all_nowait_in_write(tx, parsed)?;
                }
                let changed = tx.execute(
                    "UPDATE notification_outbox SET status = ?, policy_error_count = 0, last_error = ?, next_attempt_at_ms = NULL, claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? WHERE job_id = ? AND status = ? AND (claim_token = ? OR (claim_token IS NULL AND ? = 0))",
                    crate::db_params![STATUS_FAILED, PublishFailureClass::Malformed.reason().as_str(), now_ms, id.as_str(), status.as_str(), token.as_deref(), i64::from(token.is_some())],
                )?;
                // Failed + uncertain is a parked quarantine, not provider refusal.
                // Its frozen bytes and unresolved custody survive until verified disposition.
                if changed > 0 && !uncertain {
                    settle_outbox_if_unowned_in_write(tx, &id)?;
                }
                Ok::<_, NotificationOutboxError>(
                    (changed > 0).then(|| (PublishFailureClass::Malformed.with_error(&error), uncertain)),
                )
            })
            .await?;
        if let Some((failure, uncertain)) = failed {
            record_failure_transition(&job_id, "malformed", &failure, true, uncertain);
        }
        Ok(())
    }

    pub(super) async fn persist_parked_outbox_probe(
        &self,
        batch_size: usize,
    ) -> Result<Vec<NotificationOutboxJob>, NotificationOutboxError> {
        self.db
            .write(move |tx| {
                let mut rows = tx.query(
                    "SELECT job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, status, attempt_count, policy_error_count, claim_token, summary_sender_jid, summary_body, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist, next_attempt_at_ms FROM notification_outbox WHERE status = ? AND queue_acceptance_may_exist = 1 AND approved_payload_xml IS NOT NULL ORDER BY COALESCE(next_attempt_at_ms, 0), job_id LIMIT ?",
                    crate::db_params![STATUS_FAILED, batch_size.clamp(1, 1_000)],
                )?;
                let mut selected = Vec::new();
                while let Some(row) = rows.next_row() {
                    selected.push(row);
                }
                let now = crate::time::now_ms();
                let mut jobs = Vec::new();
                for row in selected {
                    let job_id: String = row.get(0)?;
                    let previous_probe: Option<i64> = row.get(20)?;
                    let next_probe = now.max(previous_probe.unwrap_or(0).saturating_add(1));
                    tx.execute("UPDATE notification_outbox SET next_attempt_at_ms = ? WHERE job_id = ? AND status = ? AND queue_acceptance_may_exist = 1", crate::db_params![next_probe, job_id.as_str(), STATUS_FAILED])?;
                    match decode_outbox_job(&row) {
                        Ok(job) => jobs.push(job),
                        Err(error) => {
                            tracing::warn!(job_id, %error, "parked notification proof probe skipped malformed row")
                        }
                    }
                }
                Ok(jobs)
            })
            .await
    }

    pub(super) async fn persist_terminal_notification_proof(
        &self,
        job: &NotificationOutboxJob,
        proof: CanonicalNotificationTerminalProof,
    ) -> Result<u64, NotificationOutboxError> {
        let Some(payload) = job.approved_payload.as_ref() else {
            return Ok(0);
        };
        let cancelled = proof == CanonicalNotificationTerminalProof::RegistrationRevoked;
        let status = if cancelled {
            STATUS_FAILED
        } else {
            STATUS_PUBLISHED
        };
        let now = crate::time::now_ms();
        let job = job.clone();
        let payload = String::from(payload);
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job.job_id.as_str())?;
                let changed = tx.execute(
                    "UPDATE notification_outbox SET status = ?, queue_acceptance_may_exist = CASE WHEN ? = 1 THEN 0 ELSE queue_acceptance_may_exist END, policy_error_count = 0, last_error = ?, next_attempt_at_ms = NULL, claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ?, published_at_ms = CASE WHEN ? = 1 THEN ? ELSE published_at_ms END WHERE job_id = ? AND status = ? AND (claim_token = ? OR (claim_token IS NULL AND ? = 1 AND queue_acceptance_may_exist = 1)) AND recipient_bare_jid = ? AND push_service_jid = ? AND node = ? AND approved_payload_xml = ? AND (approved_publish_options_xml = ? OR (approved_publish_options_xml IS NULL AND ? = 0))",
                    crate::db_params![status, i64::from(cancelled), if cancelled {Some("canonical notification acceptance explicitly cancelled by registration revocation")} else {None}, now, i64::from(!cancelled), now, job.job_id.as_str(), if job.status == NotificationOutboxStatus::Failed { STATUS_FAILED } else { STATUS_IN_PROGRESS }, job.claim_token.as_deref(), i64::from(job.status == NotificationOutboxStatus::Failed), job.recipient_bare_jid.to_string(), job.push_service_jid.to_string(), job.node.as_str(), payload, job.approved_publish_options.as_ref().map(String::from), i64::from(job.approved_publish_options.is_some())],
                )?;
                if changed > 0 {
                    settle_outbox_ancestry_in_write(tx, job.job_id.as_str())?;
                    crate::push_service::acknowledge_completed_outbox_in_write(
                        tx,
                        job.job_id.as_str(),
                    )?;
                }
                Ok(changed)
            })
            .await
    }

    pub(super) async fn persist_gone_registration_failure(
        &self,
        job: &NotificationOutboxJob,
        clear_invocation_uncertainty: bool,
    ) -> Result<Option<bool>, NotificationOutboxError> {
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let Some(row) = tx.query_one(
                    "SELECT queue_acceptance_may_exist FROM notification_outbox WHERE job_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![job_id.as_str(), STATUS_IN_PROGRESS, claim_token.as_deref()],
                )?
                else {
                    return Ok(None);
                };
                let uncertain = row.get::<i64>(0)? != 0 && !clear_invocation_uncertainty;
                tx.execute(
                    "UPDATE notification_outbox SET status = ?, queue_acceptance_may_exist = ?, policy_error_count = 0, last_error = ?, next_attempt_at_ms = NULL, claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? WHERE job_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![STATUS_FAILED, i64::from(uncertain), PublishFailureClass::RegistrationGone.reason().as_str(), crate::time::now_ms(), job_id.as_str(), STATUS_IN_PROGRESS, claim_token.as_deref()],
                )?;
                if !uncertain {
                    settle_outbox_if_unowned_in_write(tx, job_id.as_str())?;
                }
                Ok(Some(uncertain))
            })
            .await
    }

    pub(super) async fn persist_job_failure_check(
        &self,
        job: &NotificationOutboxJob,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT status FROM notification_outbox WHERE job_id = ?",
                crate::db_params![job.job_id.as_str()],
            )
            .await?;
        let failed = match rows.next().await? {
            Some(row) => row.get::<String>(0)? == STATUS_FAILED,
            None => false,
        };
        Ok(failed)
    }

    pub(super) async fn persist_claimed_job_policy_retry(
        &self,
        job: &NotificationOutboxJob,
        failure: &PublishFailure,
        next_policy_error_count: i64,
        exhausted: bool,
    ) -> Result<PublisherTransition, NotificationOutboxError> {
        let status = if exhausted {
            STATUS_FAILED
        } else {
            STATUS_QUEUED
        };
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        let attempt_count = job.attempt_count;
        let reason = failure.class.reason().as_str();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let uncertain = match tx.query_one(
                    "SELECT queue_acceptance_may_exist FROM notification_outbox WHERE job_id = ?",
                    crate::db_params![job_id.as_str()],
                )? {
                    Some(row) => row.get::<i64>(0)? != 0,
                    None => false,
                };
                let now_ms = crate::time::now_ms();
                let changed = tx.execute(
                    "UPDATE notification_outbox SET status = ?, policy_error_count = ?, last_error = ?, next_attempt_at_ms = ?, claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? WHERE job_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![status, next_policy_error_count, reason, if exhausted { None } else { Some(now_ms.saturating_add(if uncertain { uncertain_retry_delay_ms(next_policy_error_count.saturating_add(attempt_count)) } else { policy_retry_delay_ms(next_policy_error_count) })) }, now_ms, job_id.as_str(), STATUS_IN_PROGRESS, claim_token.as_deref()],
                )?;
                if changed > 0 && exhausted && !uncertain {
                    settle_outbox_if_unowned_in_write(tx, job_id.as_str())?;
                }
                Ok(PublisherTransition { changed, uncertain })
            })
            .await
    }

    pub(super) async fn persist_claimed_job_failure(
        &self,
        job: &NotificationOutboxJob,
        failure: &PublishFailure,
    ) -> Result<u64, NotificationOutboxError> {
        let now_ms = crate::time::now_ms();
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        let reason = failure.class.reason().as_str();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let affected = tx.execute(
                    r#"
            UPDATE notification_outbox
            SET status = ?,
                policy_error_count = 0,
                last_error = ?,
                next_attempt_at_ms = NULL,
                claimed_at_ms = NULL,
                claim_token = NULL,
                updated_at_ms = ?
            WHERE job_id = ?
              AND status = ?
              AND claim_token = ?
              AND queue_acceptance_may_exist = 0
            "#,
                    crate::db_params![
                        STATUS_FAILED,
                        reason,
                        now_ms,
                        job_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_deref(),
                    ],
                )?;
                if affected > 0 {
                    settle_outbox_if_unowned_in_write(tx, job_id.as_str())?;
                }
                Ok(affected)
            })
            .await
    }

    pub(super) async fn persist_claimed_job_retry(
        &self,
        job: &NotificationOutboxJob,
        failure: &PublishFailure,
        next_attempt_count: i64,
    ) -> Result<Option<PublisherRetryTransition>, NotificationOutboxError> {
        let job_id = job.job_id.clone();
        let claim_token = job.claim_token.clone();
        let policy_error_count = job.policy_error_count;
        let reason = failure.class.reason().as_str();
        self.db
            .write(move |tx| {
                lock_outbox_ancestry_in_write(tx, job_id.as_str())?;
                let acceptance_may_exist = match tx.query_one(
                    "SELECT queue_acceptance_may_exist FROM notification_outbox WHERE job_id = ?",
                    crate::db_params![job_id.as_str()],
                )? {
                    Some(row) => row.get::<i64>(0)? != 0,
                    None => false,
                };
                let now_ms = crate::time::now_ms();
                // Budget exhaustion stops scheduling even when acceptance remains unknown.
                // Failed + uncertain is a parked quarantine retaining payload and custody.
                let (status, next_attempt_at_ms) =
                    if next_attempt_count.saturating_add(policy_error_count) >= MAX_OUTBOX_ATTEMPTS
                    {
                        (STATUS_FAILED, None)
                    } else {
                        (
                            STATUS_QUEUED,
                            Some(now_ms.saturating_add(if acceptance_may_exist {
                                uncertain_retry_delay_ms(
                                    next_attempt_count.saturating_add(policy_error_count),
                                )
                            } else {
                                retry_delay_ms(next_attempt_count)
                            })),
                        )
                    };
                let affected = tx.execute(
                    r#"
            UPDATE notification_outbox
            SET status = ?,
                attempt_count = ?,
                last_error = ?,
                next_attempt_at_ms = ?,
                claimed_at_ms = NULL,
                claim_token = NULL,
                updated_at_ms = ?
            WHERE job_id = ?
              AND status = ?
              AND (claim_token = ? OR (claim_token IS NULL AND ? = 0))
            "#,
                    crate::db_params![
                        status,
                        next_attempt_count,
                        reason,
                        next_attempt_at_ms,
                        now_ms,
                        job_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_deref(),
                        i64::from(claim_token.is_some()),
                    ],
                )?;
                if affected == 0 {
                    return Ok(None);
                }
                if status == STATUS_FAILED && !acceptance_may_exist {
                    settle_outbox_if_unowned_in_write(tx, job_id.as_str())?;
                }
                Ok(Some(PublisherRetryTransition {
                    terminal: status == STATUS_FAILED,
                    uncertain: acceptance_may_exist,
                }))
            })
            .await
    }
}

/// Current unread count for the job's conversation, or `None` when no
/// matching inbox entry exists. The distinction is load-bearing for
/// #1126: `Some(0)` is a positive "recipient read it" signal (the
/// entry exists, unread was cleared) and suppresses the push; `None`
/// means "no information" (inbox projection lagged or its write
/// failed) and must NOT suppress.
pub(super) async fn current_unread_count_for_job(
    job: &NotificationOutboxJob,
    inbox_storage: &dyn InboxStorage,
) -> Result<Option<u32>, NotificationOutboxError> {
    let thread = Some(job.thread_id.as_str()).filter(|thread| !thread.is_empty());
    Ok(inbox_storage
        .get(job.recipient_bare_jid(), job.conversation_jid(), thread)
        .await
        .map_err(|error| NotificationOutboxError::Inbox(error.to_string()))?
        .map(|entry| entry.unread))
}

const LOCK_OUTBOX_LINEAGE_SQL: &str = "SELECT candidate_delivery_id FROM notification_outbox_lineage WHERE job_id = ? AND settled_at_ms IS NULL ORDER BY candidate_delivery_id";

const SETTLE_OUTBOX_LINEAGE_SQL: &str = "UPDATE notification_outbox_lineage SET settled_at_ms = ? WHERE job_id = ? AND settled_at_ms IS NULL";

pub(super) fn lock_outbox_ancestry_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    job_id: &str,
) -> Result<(), NotificationOutboxError> {
    if let Ok(id) = uuid::Uuid::parse_str(job_id) {
        EffectDescendantRepository::lock_all_nowait_in_write(tx, id)?;
        let mut rows = tx.query(LOCK_OUTBOX_LINEAGE_SQL, crate::db_params![job_id])?;
        while rows.next_row().is_some() {}
        EffectDescendantRepository::lock_all_nowait_in_write(tx, id)?;
    }
    Ok(())
}

pub(super) fn settle_outbox_ancestry_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    job_id: &str,
) -> Result<(), NotificationOutboxError> {
    if let Ok(id) = uuid::Uuid::parse_str(job_id) {
        EffectDescendantRepository::settle_all_raw_in_write(tx, id, chrono::Utc::now())?;
        tx.execute(
            SETTLE_OUTBOX_LINEAGE_SQL,
            crate::db_params![crate::time::now_ms(), job_id],
        )?;
    }
    Ok(())
}

const OUTBOX_EXISTS_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'notification_outbox'";

const DESCENDANT_FOUNDATION_EXISTS_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ingress_effect_descendants'";

pub(crate) fn retire_registration_outbox_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &BareJid,
    service: Option<&BareJid>,
    node: Option<&str>,
) -> Result<u64, NotificationOutboxError> {
    if tx.query_one(OUTBOX_EXISTS_SQL, ())?.is_none() {
        return Ok(0);
    }
    let canonical_custody = if tx
        .query_one(DESCENDANT_FOUNDATION_EXISTS_SQL, ())?
        .is_some()
    {
        "EXISTS (SELECT 1 FROM ingress_effect_descendants WHERE descendant_key = notification_outbox.job_id AND settled_at IS NULL)"
    } else {
        "0 = 1"
    };
    // Settled known failures are terminal history, including their original
    // diagnosis and retention tail. Only outstanding custody permits retirement.
    let eligible = format!("(status IN ('queued', 'in-progress') OR (status = 'failed' AND (queue_acceptance_may_exist = 1 OR {canonical_custody} OR EXISTS (SELECT 1 FROM notification_outbox_lineage WHERE job_id = notification_outbox.job_id AND settled_at_ms IS NULL))))");
    let service_raw = service.map(ToString::to_string);
    let mut rows = tx.query(
        &format!("SELECT job_id FROM notification_outbox WHERE recipient_bare_jid = ? AND (push_service_jid = ? OR ? = 0) AND (node = ? OR ? = 0) AND {eligible} ORDER BY job_id"),
        crate::db_params![owner.to_string(), service_raw.as_deref(), i64::from(service.is_some()), node, i64::from(node.is_some())],
    )?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next_row() {
        jobs.push(row.get::<String>(0)?);
    }
    let mut retired = 0_u64;
    for job_id in jobs {
        // Registration/node locks are held by the caller, so never wait while
        // reversing the canonical-parent-before-scheduler lock order.
        lock_outbox_ancestry_in_write(tx, &job_id)?;
        let changed = tx.execute(
            &format!("UPDATE notification_outbox SET status = ?, queue_acceptance_may_exist = 0, last_error = 'registration-revoked', next_attempt_at_ms = NULL, claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? WHERE job_id = ? AND recipient_bare_jid = ? AND (push_service_jid = ? OR ? = 0) AND (node = ? OR ? = 0) AND {eligible}"),
            crate::db_params![STATUS_FAILED, crate::time::now_ms(), job_id.as_str(), owner.to_string(), service_raw.as_deref(), i64::from(service.is_some()), node, i64::from(node.is_some())],
        )?;
        if changed > 0 {
            retired += changed;
            settle_outbox_if_unowned_in_write(tx, &job_id)?;
            crate::push_service::acknowledge_completed_outbox_in_write(tx, &job_id)?;
        }
    }
    Ok(retired)
}

const HAS_PUBLISH_QUEUE_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'push_publish_jobs'";

const LIVE_PUBLISH_JOB_SQL: &str = "SELECT 1 FROM push_publish_jobs WHERE ancestry_job_id = ? AND (status IN ('queued', 'in-progress') OR (status = 'failed' AND uncertain_send = 1 AND terminal_disposition IS NULL)) LIMIT 1";

pub(super) fn settle_outbox_if_unowned_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    job_id: &str,
) -> Result<(), NotificationOutboxError> {
    if tx.query_one(HAS_PUBLISH_QUEUE_SQL, ())?.is_some()
        && tx
            .query_one(LIVE_PUBLISH_JOB_SQL, crate::db_params![job_id])?
            .is_some()
    {
        return Ok(());
    }
    settle_outbox_ancestry_in_write(tx, job_id)
}
