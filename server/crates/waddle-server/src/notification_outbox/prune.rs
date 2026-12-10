//! Retention pruning of published/failed jobs and outboxed candidates.

use super::{
    NotificationOutboxError, NotificationOutboxPruneOutcome, NotificationOutboxStore, Row,
    STATUS_FAILED, STATUS_PUBLISHED,
};
use crate::db::WriteTransaction;
use crate::ingress_substrate::ALIAS_RETENTION;
use crate::ingress_uow::EffectDescendantRepository;
use crate::ingress_uow::IngressUowError;

/// Bound on the wait for the writer, as the lock bound of the interactive
/// prune transaction was.
const PRUNE_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

const HAS_FOUNDATION_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ingress_effect_descendants'";

const CANDIDATE_IDENTITY: &str = "recipient_bare_jid = ? AND conversation_jid = ? AND sender_jid = ? AND thread_id = ? AND stanza_id_by = ? AND stanza_id = ? AND class = ?";

impl NotificationOutboxStore {
    pub async fn prune_completed_before(
        &self,
        cutoff_ms: i64,
        batch_size: usize,
    ) -> Result<NotificationOutboxPruneOutcome, NotificationOutboxError> {
        let batch_size = batch_size.clamp(1, 10_000);
        let tail_cutoff =
            cutoff_ms.min(crate::time::now_ms().saturating_sub(ALIAS_RETENTION.num_milliseconds()));
        let has_foundation = self
            .query(HAS_FOUNDATION_SQL, ())
            .await?
            .next()
            .await?
            .is_some();
        let candidates_deleted = self
            .prune_outboxed_candidates_before(cutoff_ms, tail_cutoff, batch_size, has_foundation)
            .await?;
        let jobs_deleted = self
            .prune_jobs_before(cutoff_ms, tail_cutoff, batch_size, has_foundation)
            .await?;
        self.write_bounded(move |tx| {
            tx.execute("DELETE FROM notification_outbox_lineage WHERE settled_at_ms IS NOT NULL AND settled_at_ms < ? AND NOT EXISTS (SELECT 1 FROM notification_candidates WHERE delivery_id = notification_outbox_lineage.candidate_delivery_id) AND NOT EXISTS (SELECT 1 FROM notification_outbox WHERE job_id = notification_outbox_lineage.job_id)",
                crate::db_params![tail_cutoff])?;
            Ok(())
        })
        .await?;
        Ok(NotificationOutboxPruneOutcome {
            candidates_deleted,
            jobs_deleted,
        })
    }

    async fn prune_outboxed_candidates_before(
        &self,
        cutoff_ms: i64,
        tail_cutoff: i64,
        batch_size: usize,
        has_foundation: bool,
    ) -> Result<u64, NotificationOutboxError> {
        let foundation_guard = if has_foundation {
            "AND NOT EXISTS (SELECT 1 FROM ingress_effect_descendants WHERE descendant_key = notification_candidates.delivery_id)"
        } else {
            ""
        };
        let guards = format!(
            "outboxed_at_ms IS NOT NULL AND quarantined_at_ms IS NULL AND outboxed_at_ms < ? {foundation_guard} AND NOT EXISTS (SELECT 1 FROM notification_outbox_lineage AS lineage WHERE lineage.candidate_delivery_id = notification_candidates.delivery_id AND (lineage.settled_at_ms IS NULL OR lineage.settled_at_ms > ?))"
        );
        let mut rows = self.query(
            &format!("SELECT recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class, delivery_id FROM notification_candidates WHERE {guards} ORDER BY outboxed_at_ms, recipient_bare_jid, conversation_jid, sender_jid, thread_id, stanza_id_by, stanza_id, class LIMIT ?"),
            crate::db_params![cutoff_ms, tail_cutoff, batch_size as i64],
        ).await?;
        let mut selected = Vec::new();
        while let Some(row) = rows.next().await? {
            selected.push(row);
        }
        let mut deleted = 0;
        for row in selected {
            match self
                .prune_candidate_row(&row, &guards, cutoff_ms, tail_cutoff, has_foundation)
                .await
            {
                Ok(count) => deleted += count,
                Err(error) if prune_canonical_contention(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(deleted)
    }

    async fn prune_candidate_row(
        &self,
        row: &Row,
        guards: &str,
        cutoff_ms: i64,
        tail_cutoff: i64,
        has_foundation: bool,
    ) -> Result<u64, NotificationOutboxError> {
        // Legacy NULL delivery identities remain addressable by their complete
        // stored dedup tuple. Text stays at this database binding boundary.
        let recipient: String = row.get(0)?;
        let conversation: String = row.get(1)?;
        let sender: String = row.get(2)?;
        let thread: String = row.get(3)?;
        let stanza_by: String = row.get(4)?;
        let stanza: String = row.get(5)?;
        let class: String = row.get(6)?;
        let delivery: Option<String> = row.get(7)?;
        let guards = guards.to_owned();
        self.write_bounded(move |tx| {
            prelock_prune_ancestry(tx, delivery.as_deref(), has_foundation)?;
            let Some(row) = tx.query_one(
                &format!(
                    "SELECT delivery_id FROM notification_candidates WHERE {CANDIDATE_IDENTITY}"
                ),
                crate::db_params![
                    &recipient,
                    &conversation,
                    &sender,
                    &thread,
                    &stanza_by,
                    &stanza,
                    &class
                ],
            )?
            else {
                return Ok(0);
            };
            let current_delivery: Option<String> = row.get(0)?;
            // Recheck after the child lock. Any newly discovered canonical parent
            // is acquired NOWAIT, so this lock cannot introduce an inverted wait.
            prelock_prune_ancestry(tx, current_delivery.as_deref(), has_foundation)?;
            Ok(tx.execute(
                &format!(
                    "DELETE FROM notification_candidates WHERE {CANDIDATE_IDENTITY} AND {guards}"
                ),
                crate::db_params![
                    &recipient,
                    &conversation,
                    &sender,
                    &thread,
                    &stanza_by,
                    &stanza,
                    &class,
                    cutoff_ms,
                    tail_cutoff
                ],
            )?)
        })
        .await
    }

    async fn prune_jobs_before(
        &self,
        cutoff_ms: i64,
        tail_cutoff: i64,
        batch_size: usize,
        has_foundation: bool,
    ) -> Result<u64, NotificationOutboxError> {
        let foundation_guard = if has_foundation {
            "AND NOT EXISTS (SELECT 1 FROM ingress_effect_descendants WHERE descendant_key = notification_outbox.job_id)"
        } else {
            ""
        };
        let guards = format!(
            "status IN (?, ?) AND (status != '{STATUS_FAILED}' OR queue_acceptance_may_exist = 0) AND updated_at_ms < ? {foundation_guard} AND NOT EXISTS (SELECT 1 FROM notification_outbox_lineage AS lineage WHERE lineage.job_id = notification_outbox.job_id AND (lineage.settled_at_ms IS NULL OR lineage.settled_at_ms > ?))"
        );
        let mut rows = self.query(
            &format!("SELECT job_id FROM notification_outbox WHERE {guards} ORDER BY updated_at_ms, job_id LIMIT ?"),
            crate::db_params![STATUS_PUBLISHED, STATUS_FAILED, cutoff_ms, tail_cutoff, batch_size as i64],
        ).await?;
        let mut selected = Vec::new();
        while let Some(row) = rows.next().await? {
            selected.push(row.get::<String>(0)?);
        }
        let mut deleted = 0;
        for job in selected {
            match self
                .prune_job_row(&job, &guards, cutoff_ms, tail_cutoff, has_foundation)
                .await
            {
                Ok(count) => deleted += count,
                Err(error) if prune_canonical_contention(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(deleted)
    }

    async fn prune_job_row(
        &self,
        job: &str,
        guards: &str,
        cutoff_ms: i64,
        tail_cutoff: i64,
        has_foundation: bool,
    ) -> Result<u64, NotificationOutboxError> {
        let job = job.to_owned();
        let guards = guards.to_owned();
        self.write_bounded(move |tx| {
            prelock_prune_ancestry(tx, Some(&job), has_foundation)?;
            if tx
                .query_one(
                    "SELECT job_id FROM notification_outbox WHERE job_id = ?",
                    crate::db_params![job.as_str()],
                )?
                .is_none()
            {
                return Ok(0);
            }
            prelock_prune_ancestry(tx, Some(&job), has_foundation)?;
            // Transfer exact completed-owner authority before deleting its last row.
            // This and DELETE roll back together; foreign stores remain conservative.
            crate::push_service::acknowledge_completed_outbox_in_write(tx, &job)?;
            Ok(tx.execute(
                &format!("DELETE FROM notification_outbox WHERE job_id = ? AND {guards}"),
                crate::db_params![
                    job.as_str(),
                    STATUS_PUBLISHED,
                    STATUS_FAILED,
                    cutoff_ms,
                    tail_cutoff
                ],
            )?)
        })
        .await
    }

    async fn write_bounded<T, F>(&self, command: F) -> Result<T, NotificationOutboxError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, NotificationOutboxError>
            + Send
            + 'static,
    {
        crate::ingress_uow::write_within(
            &self.db,
            PRUNE_ACQUISITION,
            || IngressUowError::Timeout.into(),
            command,
        )
        .await
    }
}

fn prelock_prune_ancestry(
    tx: &mut WriteTransaction<'_, '_>,
    identity: Option<&str>,
    has_foundation: bool,
) -> Result<(), NotificationOutboxError> {
    if has_foundation {
        if let Some(id) = identity.and_then(|value| uuid::Uuid::parse_str(value).ok()) {
            EffectDescendantRepository::lock_all_nowait_in_write(tx, id)?;
        }
    }
    Ok(())
}

fn prune_canonical_contention(error: &NotificationOutboxError) -> bool {
    matches!(error, NotificationOutboxError::Ancestry(error)
        if error.retry_class() == crate::ingress_uow::DbRetryClass::CanonicalLockContention)
}

#[cfg(test)]
mod tests;
