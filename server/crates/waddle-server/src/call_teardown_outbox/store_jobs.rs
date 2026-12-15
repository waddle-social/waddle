use super::store::{
    select_columns, OWNERSHIP_RETRY_DELAY_MS, STATUS_DONE, STATUS_FAILED, STATUS_IN_PROGRESS,
    STATUS_QUEUED,
};
use super::store_rows::decode_job;
use super::CallTeardownOutboxError;
use super::{
    CallTeardownIntentId, CallTeardownJob, CallTeardownLastError, CallTeardownOutboxStore,
    CallTeardownRetryOutcome, CallTeardownRetryReason, CallTeardownStatus, ClaimToken,
    CLAIM_TIMEOUT_MS, MAX_ATTEMPTS,
};
use crate::audit_trail::AuditTrailStore;
use crate::call_binding::CallBindingStore;
use crate::db::{write_settled, Settle, WriteTransaction};
use waddle_sfu::CallBindingId;

// Terminal actor-only sweeps and authorization rechecks can remain deferred until a dormant room
// acquires an owner again. Reserve a separate share of every batch for
// them, rather than letting an arbitrarily old dormant-room backlog
// consume every provider teardown slot.
const TERMINAL_MUJI_SWEEP: &str =
    "(action='muji_room_sweep' AND binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL)";
const DEFERRED_ROOM_WORK: &str =
    "(action='recheck_muc_authorization' OR (action='muji_room_sweep' AND binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL))";

impl CallTeardownOutboxStore {
    /// Settle only this exact provider operation after its conservative
    /// quarantine. A still-live token and its removal marker remain a
    /// durable obligation, even if the queue job has become terminal.
    pub(super) fn settle_exact_operation(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: CallBindingId,
        intent_id: &CallTeardownIntentId,
        now_ms: i64,
    ) -> Result<(), CallTeardownOutboxError> {
        if CallBindingStore::settle_abandoned_operation(tx, binding_id, intent_id, now_ms)? {
            AuditTrailStore::clear_participant_removal(tx, binding_id, intent_id)?;
        }
        Ok(())
    }

    /// Read binding custody from the exact persisted queue row, not a
    /// possibly stale caller snapshot. Called only after its claim CAS
    /// succeeds in the same write transaction.
    fn settle_job_operation(
        tx: &mut WriteTransaction<'_, '_>,
        intent_id: &CallTeardownIntentId,
        now_ms: i64,
    ) -> Result<(), CallTeardownOutboxError> {
        let binding_id = {
            let mut rows = tx.query(
                "SELECT binding_id FROM call_teardown_outbox WHERE intent_id=?",
                crate::db_params![intent_id.as_str()],
            )?;
            let Some(row) = rows.next_row() else {
                return Ok(());
            };
            row.get::<Option<String>>(0)?
        };
        let Some(binding_id) = binding_id else {
            return Ok(());
        };
        let binding_id = uuid::Uuid::parse_str(&binding_id)
            .map(CallBindingId::from_uuid)
            .map_err(|_| CallTeardownOutboxError::InvalidBindingId(binding_id))?;
        Self::settle_exact_operation(tx, binding_id, intent_id, now_ms)
    }

    pub async fn claim_due(
        &self,
        batch_size: usize,
    ) -> Result<Vec<CallTeardownJob>, CallTeardownOutboxError> {
        self.claim_due_at(batch_size, crate::time::now_ms()).await
    }

    pub(super) async fn claim_due_at(
        &self,
        batch_size: usize,
        now_ms: i64,
    ) -> Result<Vec<CallTeardownJob>, CallTeardownOutboxError> {
        let batch_size = batch_size.clamp(1, 1_000);
        let mut selected = self.select_due_at(batch_size, now_ms, false).await?;
        // Keep at least one regular-work slot when both classes are busy.
        // A singleton batch prioritizes ordinary work, while terminal
        // sweeps can still be claimed by their owner during preparation.
        let deferred_quota = if batch_size == 1 {
            0
        } else {
            (batch_size / 4).max(1)
        };
        let deferred_limit = deferred_quota.max(batch_size - selected.len());
        if deferred_limit != 0 {
            let deferred = self.select_due_at(deferred_limit, now_ms, true).await?;
            // Lend unused capacity in either direction; don't leave a
            // batch partially empty when just one class has due rows.
            selected.truncate(batch_size - deferred.len());
            selected.extend(deferred);
        }
        self.claim_selected_at(selected, now_ms, now_ms).await
    }

    async fn select_due_at(
        &self,
        limit: usize,
        now_ms: i64,
        deferred: bool,
    ) -> Result<Vec<CallTeardownJob>, CallTeardownOutboxError> {
        let stale_before_ms = now_ms.saturating_sub(CLAIM_TIMEOUT_MS);
        let class_predicate = if deferred {
            DEFERRED_ROOM_WORK.to_owned()
        } else {
            format!("NOT {DEFERRED_ROOM_WORK}")
        };
        // A deferred row re-enters the eligible queue at its new due
        // time, not its original creation time. This also rotates
        // terminal sweeps so a live owner's later sweep can be tried
        // behind dormant rooms without being perpetually overtaken.
        let order_by = if deferred {
            "COALESCE(claimed_at_ms, next_attempt_at_ms, created_at_ms) ASC, created_at_ms ASC, intent_id ASC"
        } else {
            "created_at_ms ASC, intent_id ASC"
        };
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                &format!(
                    "{} WHERE ((\
                        status = ? AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?)\
                     ) OR (\
                        status = ? AND claimed_at_ms IS NOT NULL AND claimed_at_ms <= ?\
                     )) AND {class_predicate} ORDER BY {order_by} LIMIT ?",
                    select_columns(),
                ),
                crate::db_params![
                    STATUS_QUEUED,
                    now_ms,
                    STATUS_IN_PROGRESS,
                    stale_before_ms,
                    limit,
                ],
            )
            .await?;
        let mut selected = Vec::new();
        while let Some(row) = rows.next().await? {
            selected.push(decode_job(&row)?);
        }
        Ok(selected)
    }

    /// A room's live owner can finish a previous call's pure actor sweep
    /// immediately at fresh admission, independent of non-owner deferral.
    /// Never displace another still-live claim.
    pub(super) async fn claim_terminal_muji_for_call(
        &self,
        call_id: &waddle_sfu::CallId,
        now_ms: i64,
    ) -> Result<Option<CallTeardownJob>, CallTeardownOutboxError> {
        let stale_before_ms = now_ms.saturating_sub(CLAIM_TIMEOUT_MS);
        let connection = self.db.guard().await?;
        let mut rows = connection.query(
            &format!("{} WHERE call_id=? AND {TERMINAL_MUJI_SWEEP} AND (status=? OR (status=? AND claimed_at_ms<=?)) ORDER BY created_at_ms ASC, intent_id ASC LIMIT 1", select_columns()),
            crate::db_params![call_id.as_str(), STATUS_QUEUED, STATUS_IN_PROGRESS, stale_before_ms],
        ).await?;
        let selected = match rows.next().await? {
            Some(row) => vec![decode_job(&row)?],
            None => Vec::new(),
        };
        drop(rows);
        drop(connection);
        Ok(self
            .claim_selected_at(selected, now_ms, i64::MAX)
            .await?
            .pop())
    }

    /// Claim only the unbound effects this inline attempt owns. The regular
    /// drain may have won the race after enqueue. Never run its job twice.
    pub(super) async fn claim_inline(
        self: &std::sync::Arc<Self>,
        ids: &[CallTeardownIntentId],
    ) -> Result<waddle_sfu::HangupPersistence, CallTeardownOutboxError> {
        let mut selected = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(job) = self.find(id).await? else {
                return Ok(waddle_sfu::HangupPersistence::Queued);
            };
            if job.intent.binding_id.is_some() || job.status != CallTeardownStatus::Queued {
                return Ok(waddle_sfu::HangupPersistence::Queued);
            }
            selected.push(job);
        }
        let now = crate::time::now_ms();
        let jobs = self.claim_selected_at(selected, now, now).await?;
        if jobs.len() != ids.len() {
            for job in jobs {
                self.release_claim(&job).await?;
            }
            return Ok(waddle_sfu::HangupPersistence::Queued);
        }
        let store = std::sync::Arc::clone(self);
        Ok(waddle_sfu::HangupPersistence::Inline(Box::new(
            move |results| {
                Box::pin(async move {
                    for (job, success) in jobs.into_iter().zip(results) {
                        let result = if success {
                            store.mark_done(&job).await
                        } else {
                            store.release_claim(&job).await
                        };
                        if let Err(error) = result {
                            tracing::warn!(%error, "inline teardown settlement failed; claim will expire");
                        }
                    }
                })
            },
        )))
    }

    async fn claim_selected_at(
        &self,
        selected: Vec<CallTeardownJob>,
        now_ms: i64,
        due_before_ms: i64,
    ) -> Result<Vec<CallTeardownJob>, CallTeardownOutboxError> {
        let stale_before_ms = now_ms.saturating_sub(CLAIM_TIMEOUT_MS);

        let mut claimed = Vec::with_capacity(selected.len());
        for mut job in selected {
            let claim_token = ClaimToken::new();
            let connection = self.db.guard().await?;
            let affected = connection
                .execute(
                    "UPDATE call_teardown_outbox \
                     SET status = ?, claimed_at_ms = ?, claim_token = ?, updated_at_ms = ? \
                     WHERE intent_id = ? AND (\
                        (status = ? AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?)) \
                        OR (status = ? AND claimed_at_ms IS NOT NULL AND claimed_at_ms <= ?)\
                     )",
                    crate::db_params![
                        STATUS_IN_PROGRESS,
                        now_ms,
                        claim_token.as_str(),
                        now_ms,
                        job.intent_id.as_str(),
                        STATUS_QUEUED,
                        due_before_ms,
                        STATUS_IN_PROGRESS,
                        stale_before_ms,
                    ],
                )
                .await?;
            if affected == 1 {
                job.status = CallTeardownStatus::InProgress;
                job.claim_token = Some(claim_token);
                claimed.push(job);
            }
        }
        Ok(claimed)
    }

    pub async fn mark_done(&self, job: &CallTeardownJob) -> Result<bool, CallTeardownOutboxError> {
        self.mark_done_at(job, crate::time::now_ms()).await
    }

    pub(super) async fn mark_done_at(
        &self,
        job: &CallTeardownJob,
        now_ms: i64,
    ) -> Result<bool, CallTeardownOutboxError> {
        let intent_id = job.intent_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                let affected = tx.execute(
                    "UPDATE call_teardown_outbox \
                 SET status = ?, last_error = NULL, next_attempt_at_ms = NULL, \
                     claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? \
                 WHERE intent_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![
                        STATUS_DONE,
                        now_ms,
                        intent_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_ref().map(ClaimToken::as_str),
                    ],
                )?;
                if affected == 1 {
                    Self::settle_job_operation(tx, &intent_id, now_ms)?;
                }
                Ok(affected == 1)
            })
            .await
    }

    /// Releases a claim without counting an execution attempt. The drain uses
    /// this when another node owns the intent's clustered room/user scope or
    /// when claim lookup itself is unavailable.
    pub async fn release_claim(
        &self,
        job: &CallTeardownJob,
    ) -> Result<bool, CallTeardownOutboxError> {
        self.release_claim_at(job, crate::time::now_ms()).await
    }

    pub(super) async fn release_claim_at(
        &self,
        job: &CallTeardownJob,
        now_ms: i64,
    ) -> Result<bool, CallTeardownOutboxError> {
        self.release_claim_inner(job, now_ms, false).await
    }

    /// Abandon an operation that no longer has local owner/producer custody,
    /// without discarding a genuinely uncertain provider reservation.
    pub(super) async fn release_abandoned_claim_at(
        &self,
        job: &CallTeardownJob,
        now_ms: i64,
    ) -> Result<bool, CallTeardownOutboxError> {
        self.release_claim_inner(job, now_ms, true).await
    }

    async fn release_claim_inner(
        &self,
        job: &CallTeardownJob,
        now_ms: i64,
        abandoned: bool,
    ) -> Result<bool, CallTeardownOutboxError> {
        let next_attempt_at_ms = now_ms.saturating_add(OWNERSHIP_RETRY_DELAY_MS);
        let intent_id = job.intent_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                let affected = tx.execute(
                    "UPDATE call_teardown_outbox \
                 SET status = ?, next_attempt_at_ms = ?, claimed_at_ms = NULL, \
                     claim_token = NULL, updated_at_ms = ? \
                 WHERE intent_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![
                        STATUS_QUEUED,
                        next_attempt_at_ms,
                        now_ms,
                        intent_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_ref().map(ClaimToken::as_str),
                    ],
                )?;
                if affected == 1 && abandoned {
                    Self::settle_job_operation(tx, &intent_id, now_ms)?;
                }
                Ok(affected == 1)
            })
            .await
    }

    /// Renew only the exact still-terminal Muji claim. Called inside the
    /// room actor turn immediately before clearing an advertisement, so
    /// a delayed mailbox request cannot outlive its durable cleanup fence.
    pub(crate) async fn renew_terminal_muji_claim(
        &self,
        job: &CallTeardownJob,
    ) -> Result<bool, CallTeardownOutboxError> {
        let now_ms = crate::time::now_ms();
        let connection = self.db.guard().await?;
        let affected = connection
            .execute(
                "UPDATE call_teardown_outbox SET claimed_at_ms=MAX(claimed_at_ms, ?), updated_at_ms=MAX(updated_at_ms, ?) \
                 WHERE intent_id=? AND status=? AND claim_token=? AND action='muji_room_sweep' \
                   AND EXISTS (SELECT 1 FROM call_sfu_bindings b WHERE b.binding_id=call_teardown_outbox.binding_id AND b.call_id=call_teardown_outbox.call_id AND b.ended_at_ms IS NOT NULL) \
                   AND NOT EXISTS (SELECT 1 FROM call_sfu_bindings b WHERE b.call_id=call_teardown_outbox.call_id AND b.ended_at_ms IS NULL)",
                crate::db_params![
                    now_ms,
                    now_ms,
                    job.intent_id.as_str(),
                    STATUS_IN_PROGRESS,
                    job.claim_token.as_ref().map(ClaimToken::as_str),
                ],
            )
            .await?;
        Ok(affected == 1)
    }

    pub async fn fail_claim(
        &self,
        job: &CallTeardownJob,
        error: CallTeardownLastError,
    ) -> Result<bool, CallTeardownOutboxError> {
        self.fail_claim_at(job, error, crate::time::now_ms()).await
    }

    pub(super) async fn fail_claim_at(
        &self,
        job: &CallTeardownJob,
        error: CallTeardownLastError,
        now_ms: i64,
    ) -> Result<bool, CallTeardownOutboxError> {
        let intent_id = job.intent_id.clone();
        let claim_token = job.claim_token.clone();
        self.db
            .write(move |tx| {
                let affected = tx.execute(
                    "UPDATE call_teardown_outbox \
                 SET status = ?, last_error = ?, next_attempt_at_ms = NULL, \
                     claimed_at_ms = NULL, claim_token = NULL, updated_at_ms = ? \
                 WHERE intent_id = ? AND status = ? AND claim_token = ?",
                    crate::db_params![
                        STATUS_FAILED,
                        error.as_db_value(),
                        now_ms,
                        intent_id.as_str(),
                        STATUS_IN_PROGRESS,
                        claim_token.as_ref().map(ClaimToken::as_str),
                    ],
                )?;
                if affected == 1 {
                    Self::settle_job_operation(tx, &intent_id, now_ms)?;
                }
                Ok(affected == 1)
            })
            .await
    }

    pub async fn retry_or_fail(
        &self,
        job: &CallTeardownJob,
        error: CallTeardownRetryReason,
    ) -> Result<CallTeardownRetryOutcome, CallTeardownOutboxError> {
        self.retry_or_fail_at(job, error, crate::time::now_ms())
            .await
    }

    pub(super) async fn retry_or_fail_at(
        &self,
        job: &CallTeardownJob,
        error: CallTeardownRetryReason,
        now_ms: i64,
    ) -> Result<CallTeardownRetryOutcome, CallTeardownOutboxError> {
        let attempt_count = job.attempt_count.saturating_add(1);
        let failed = attempt_count >= MAX_ATTEMPTS && !error.is_infrastructure_transient();
        let status = if failed { STATUS_FAILED } else { STATUS_QUEUED };
        let next_attempt_at_ms =
            (!failed).then(|| now_ms.saturating_add(super::retry_delay_ms(attempt_count)));
        let intent_id = job.intent_id.clone();
        let claim_token = job.claim_token.clone();
        let error_code = error.as_db_value();
        write_settled(&self.db, move |tx| {
            let affected = tx.execute(
                "UPDATE call_teardown_outbox \
                 SET status = ?, attempt_count = ?, last_error = ?, \
                     next_attempt_at_ms = ?, claimed_at_ms = NULL, claim_token = NULL, \
                     updated_at_ms = ? \
                 WHERE intent_id = ? AND status = ? AND claim_token = ?",
                crate::db_params![
                    status,
                    attempt_count,
                    error_code,
                    next_attempt_at_ms,
                    now_ms,
                    intent_id.as_str(),
                    STATUS_IN_PROGRESS,
                    claim_token.as_ref().map(ClaimToken::as_str),
                ],
            )?;
            if affected == 0 {
                return Ok(Settle::Rollback(CallTeardownRetryOutcome::ClaimLost));
            }
            if failed {
                Self::settle_job_operation(tx, &intent_id, now_ms)?;
            }
            Ok(Settle::Commit(if failed {
                CallTeardownRetryOutcome::Failed { attempt_count }
            } else {
                CallTeardownRetryOutcome::Requeued { attempt_count }
            }))
        })
        .await
    }
}
