//! Bounded completion of known failures deferred by canonical lock contention.
//! This never resumes a provider send or settles an uncertain acceptance.

use crate::db::{Settle, WriteTransaction};

use super::publish_jobs::{
    acknowledge_completed_outbox_in_write, get_publish_job_in_write,
    has_notification_outbox_frozen_schema_in_write, lock_notification_ancestry_typed_in_write,
    pending_notification_custody_sql, read_publish_job_claim_token_in_write,
    settle_terminal_notification_ancestry_in_write, NotificationAncestryLockError,
};
use super::store::{
    database_error, lock_node_in_write, lock_owner_in_write, write_committed, write_settled,
};
use super::DatabasePushServiceStore;
use waddle_xmpp::XmppError;

impl DatabasePushServiceStore {
    /// Rotate failed known jobs across bounded batches, including past a
    /// contended parent. A failed row's idle retry timestamp is only a probe
    /// cursor; its status excludes it from the provider scheduler.
    pub(super) async fn reconcile_failed_publish_job_custody(
        &self,
        limit: usize,
    ) -> Result<u64, XmppError> {
        let now_ms = crate::time::now_ms();
        let jobs = write_committed(&self.db, move |tx| {
            rotate_failed_publish_jobs_in_write(tx, limit, now_ms)
        })
        .await?;

        let mut settled = 0;
        for id in jobs {
            match self.settle_known_failure(&id, now_ms).await {
                Ok(true) => settled += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(job_id = id, %error, "known push failure settlement deferred");
                }
            }
        }
        Ok(settled)
    }

    async fn settle_known_failure(&self, id: &str, now_ms: i64) -> Result<bool, XmppError> {
        let job_id = id.to_owned();
        let settled = write_settled(&self.db, move |tx| {
            settle_known_failure_in_write(tx, &job_id, now_ms)
        })
        .await?;
        if settled {
            tracing::info!(
                job_id = id,
                disposition = "known_failure_settled",
                "push custody transition"
            );
        }
        Ok(settled)
    }
}

/// The failed known jobs to settle next, their probe cursors rotated.
fn rotate_failed_publish_jobs_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    limit: usize,
    now_ms: i64,
) -> Result<Vec<String>, XmppError> {
    let pending = pending_notification_custody_sql(tx)?;
    let lock = { "" };
    let mut rows = tx.query(
        &format!("SELECT job_id FROM push_publish_jobs WHERE status = 'failed' AND uncertain_send = 0 AND terminal_disposition IS NULL AND ancestry_job_id IS NOT NULL AND ({pending}) ORDER BY COALESCE(next_retry_at_ms, 0), job_id LIMIT ?{lock}"),
        crate::db_params![limit.clamp(1, 1_000)],
    ).map_err(database_error)?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next_row() {
        jobs.push(row.get::<String>(0).map_err(database_error)?);
    }
    // Hold only scheduler row locks during rotation and release them
    // before requesting ancestry. Rows held by another operation are skipped.
    for id in &jobs {
        tx.execute(
            "UPDATE push_publish_jobs SET next_retry_at_ms = CASE WHEN next_retry_at_ms >= 9223372036854775807 THEN next_retry_at_ms WHEN next_retry_at_ms >= ? THEN next_retry_at_ms + 1 ELSE ? END WHERE job_id = ? AND status = 'failed' AND uncertain_send = 0 AND terminal_disposition IS NULL",
            crate::db_params![now_ms, now_ms, id.as_str()],
        ).map_err(database_error)?;
    }
    Ok(jobs)
}

/// `true` when the failed job's custody was settled; a contended parent, a
/// vanished job or a lost race settle nothing and roll back.
fn settle_known_failure_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    id: &str,
    now_ms: i64,
) -> Result<Settle<bool>, XmppError> {
    let Some(job) = get_publish_job_in_write(tx, id)? else {
        return Ok(Settle::Rollback(false));
    };
    match lock_notification_ancestry_typed_in_write(tx, &job) {
        Ok(()) => {}
        Err(NotificationAncestryLockError::Contended) => return Ok(Settle::Rollback(false)),
        Err(NotificationAncestryLockError::Failed(error)) => return Err(error),
    }
    lock_owner_in_write(tx, job.owner_bare_jid(), now_ms)?;
    lock_node_in_write(tx, job.node(), now_ms)?;
    // Failed rows have no claim token, but the read still acquires their
    // NOWAIT row lock and rejects a writer racing the discovery pass.
    read_publish_job_claim_token_in_write(tx, id)?;
    let pending = pending_notification_custody_sql(tx)?;
    let changed = tx.execute(
        &format!("UPDATE push_publish_jobs SET next_retry_at_ms = next_retry_at_ms WHERE job_id = ? AND status = 'failed' AND uncertain_send = 0 AND terminal_disposition IS NULL AND ({pending})"),
        crate::db_params![id],
    ).map_err(database_error)?;
    if changed == 0 {
        return Ok(Settle::Rollback(false));
    }
    // Catch a parent attached after the initial discovery without creating
    // an inverted wait. The durable failed/known row remains fenced.
    lock_notification_ancestry_typed_in_write(tx, &job).map_err(|error| match error {
        NotificationAncestryLockError::Contended => {
            XmppError::internal("notification ancestry unavailable")
        }
        NotificationAncestryLockError::Failed(error) => error,
    })?;
    settle_terminal_notification_ancestry_in_write(tx, &job)?;
    if has_notification_outbox_frozen_schema_in_write(tx)? {
        if let Some(ancestry) = job.ancestry_job_id() {
            acknowledge_completed_outbox_in_write(tx, &ancestry.to_string())
                .map_err(|error| XmppError::internal(error.to_string()))?;
        }
    }
    Ok(Settle::Commit(true))
}
