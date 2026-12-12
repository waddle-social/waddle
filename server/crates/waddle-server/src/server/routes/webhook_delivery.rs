//! Durable delivery ledger for LiveKit webhook idempotency.
//!
//! One ledger per tenant, on the tenant's own database (`webhook_deliveries`
//! in the tenant baseline schema). LiveKit is one shared SFU, so event ids are
//! unique per SFU, not per tenant; the ledger nevertheless keys every row by
//! tenant, so tenants that still share the deployment's database never see
//! each other's deliveries.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use thiserror::Error;
use waddle_broker_core::identity::TenantId;

use crate::db::{Database, DatabaseError, WriteTransaction};

const DONE_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const PROCESSING_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
const PRUNE_BATCH_SIZE: i64 = 128;
/// Retention pruning is amortized: at most one observe per interval pays
/// the DELETE cost, keeping the hot webhook-ingest transaction small.
const PRUNE_INTERVAL_MS: i64 = 60 * 1000;

/// Validated LiveKit webhook delivery identifier — the idempotency
/// ledger's primary key. Classified once where the verified payload is
/// parsed so no raw string crosses the storage/CAS boundary (#1612
/// review round 9).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WebhookEventId(String);

impl WebhookEventId {
    /// `None` for an empty/whitespace id: LiveKit has historically
    /// shipped payloads without one, and the dedupe path treats those
    /// as "not deduplicable" rather than keying the ledger on "".
    pub(crate) fn try_new(id: &str) -> Option<Self> {
        let id = id.trim();
        (!id.is_empty()).then(|| Self(id.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for WebhookEventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebhookDeliveryObservation {
    Processing { first_seen_ms: i64 },
    Done,
}

#[derive(Debug, Error)]
pub(crate) enum WebhookDeliveryError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error("webhook delivery row has invalid status '{0}'")]
    InvalidStatus(String),
    #[error("webhook delivery '{0}' was not observed before completion")]
    UnknownDelivery(String),
}

#[async_trait]
pub(crate) trait WebhookDeliveryStore: Send + Sync {
    async fn observe(
        &self,
        event_id: &WebhookEventId,
    ) -> Result<WebhookDeliveryObservation, WebhookDeliveryError>;

    async fn complete(&self, event_id: &WebhookEventId) -> Result<(), WebhookDeliveryError>;
}

/// One tenant's delivery ledger.
pub(crate) struct DatabaseWebhookDeliveryStore {
    db: Database,
    tenant_id: TenantId,
    last_pruned_at_ms: Arc<AtomicI64>,
}

impl DatabaseWebhookDeliveryStore {
    /// The ledger of `tenant_id` on `db`, a baseline-schema database that
    /// holds the tenant's rows: its own, or the deployment's shared one.
    pub(crate) fn new(db: Database, tenant_id: TenantId) -> Self {
        Self {
            db,
            tenant_id,
            last_pruned_at_ms: Arc::new(AtomicI64::new(0)),
        }
    }

    /// The ledger row key: the event id scoped to this tenant. A tenant id is
    /// a DNS name, so `/` never occurs in it and the prefix is unambiguous.
    fn row_key(&self, event_id: &WebhookEventId) -> String {
        format!("{}/{}", self.tenant_id.as_str(), event_id.as_str())
    }

    async fn observe_at(
        &self,
        event_id: &WebhookEventId,
        now_ms: i64,
    ) -> Result<WebhookDeliveryObservation, WebhookDeliveryError> {
        let key = self.row_key(event_id);
        let event_id = event_id.as_str().to_owned();
        let last_pruned_at_ms = Arc::clone(&self.last_pruned_at_ms);
        self.db
            .write(move |tx| {
                // The prune slot is claimed once the transaction has begun.
                if claim_prune_slot(&last_pruned_at_ms, now_ms) {
                    prune(tx, now_ms)?;
                }
                observe(tx, &key, &event_id, now_ms)
            })
            .await
    }

    async fn complete_at(
        &self,
        event_id: &WebhookEventId,
        now_ms: i64,
    ) -> Result<(), WebhookDeliveryError> {
        let key = self.row_key(event_id);
        let connection = self.db.guard().await?;
        let updated = connection
            .execute(
                "UPDATE webhook_deliveries \
                 SET status = 'done', completed_at_ms = ? \
                 WHERE event_id = ? AND status = 'processing'",
                crate::db_params![now_ms, key.as_str()],
            )
            .await?;
        if updated == 1 {
            return Ok(());
        }

        let mut rows = connection
            .query(
                "SELECT status FROM webhook_deliveries WHERE event_id = ?",
                crate::db_params![key.as_str()],
            )
            .await?;
        let status = rows
            .next()
            .await?
            .ok_or_else(|| WebhookDeliveryError::UnknownDelivery(event_id.as_str().to_owned()))?
            .get::<String>(0)?;
        match status.as_str() {
            "done" => Ok(()),
            "processing" => Err(WebhookDeliveryError::UnknownDelivery(
                event_id.as_str().to_owned(),
            )),
            _ => Err(WebhookDeliveryError::InvalidStatus(status)),
        }
    }

    /// The recorded status and attempt count of `event_id`, if it has a row.
    #[cfg(test)]
    async fn row(
        &self,
        event_id: &WebhookEventId,
    ) -> Result<Option<(WebhookDeliveryObservation, i64)>, WebhookDeliveryError> {
        let key = self.row_key(event_id);
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                "SELECT status, attempt_count, first_seen_ms FROM webhook_deliveries WHERE event_id = ?",
                crate::db_params![key.as_str()],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        let observation = match row.get::<String>(0)?.as_str() {
            "done" => WebhookDeliveryObservation::Done,
            "processing" => WebhookDeliveryObservation::Processing {
                first_seen_ms: row.get(2)?,
            },
            other => return Err(WebhookDeliveryError::InvalidStatus(other.to_owned())),
        };
        Ok(Some((observation, row.get::<i64>(1)?)))
    }

    #[cfg(test)]
    pub(crate) async fn status(
        &self,
        event_id: &WebhookEventId,
    ) -> Result<Option<WebhookDeliveryObservation>, WebhookDeliveryError> {
        Ok(self.row(event_id).await?.map(|(status, _)| status))
    }

    #[cfg(test)]
    pub(crate) async fn attempt_count(
        &self,
        event_id: &WebhookEventId,
    ) -> Result<Option<i64>, WebhookDeliveryError> {
        Ok(self.row(event_id).await?.map(|(_, attempts)| attempts))
    }
}

/// At most one observe per [`PRUNE_INTERVAL_MS`] wins the CAS and
/// carries the retention DELETEs; everyone else skips them. The
/// first observe of a store's lifetime (sentinel `0`) always
/// prunes, independent of the caller's clock domain.
fn claim_prune_slot(last_pruned_at_ms: &AtomicI64, now_ms: i64) -> bool {
    let last = last_pruned_at_ms.load(Ordering::Relaxed);
    (last == 0 || now_ms.saturating_sub(last) >= PRUNE_INTERVAL_MS)
        && last_pruned_at_ms
            .compare_exchange(last, now_ms.max(1), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

fn prune(tx: &mut WriteTransaction<'_, '_>, now_ms: i64) -> Result<(), DatabaseError> {
    let prune_before_ms = now_ms.saturating_sub(DONE_RETENTION_MS);
    let processing_prune_before_ms = now_ms.saturating_sub(PROCESSING_RETENTION_MS);
    tx.execute(
        "DELETE FROM webhook_deliveries \
         WHERE event_id IN (\
             SELECT event_id FROM webhook_deliveries \
             WHERE status = 'done' AND completed_at_ms < ? \
             ORDER BY completed_at_ms ASC LIMIT ?\
         )",
        crate::db_params![prune_before_ms, PRUNE_BATCH_SIZE],
    )?;
    // LiveKit abandons webhook retries within minutes. Reaping a
    // day-old `processing` row therefore only re-opens idempotent
    // reprocessing for a delivery we will not hear about again.
    tx.execute(
        "DELETE FROM webhook_deliveries \
         WHERE event_id IN (\
             SELECT event_id FROM webhook_deliveries \
             WHERE status = 'processing' AND first_seen_ms < ? \
             ORDER BY first_seen_ms ASC LIMIT ?\
         )",
        crate::db_params![processing_prune_before_ms, PRUNE_BATCH_SIZE],
    )?;
    Ok(())
}

fn observe(
    tx: &mut WriteTransaction<'_, '_>,
    key: &str,
    event_id: &str,
    now_ms: i64,
) -> Result<WebhookDeliveryObservation, WebhookDeliveryError> {
    let inserted = tx.execute(
        "INSERT INTO webhook_deliveries (\
            event_id, status, attempt_count, first_seen_ms, completed_at_ms\
         ) VALUES (?, 'processing', 1, ?, NULL) \
         ON CONFLICT(event_id) DO NOTHING",
        crate::db_params![key, now_ms],
    )?;
    if inserted == 1 {
        return Ok(WebhookDeliveryObservation::Processing {
            first_seen_ms: now_ms,
        });
    }

    tx.execute(
        "UPDATE webhook_deliveries
         SET attempt_count = attempt_count + 1
         WHERE event_id = ? AND status = 'processing'",
        crate::db_params![key],
    )?;
    let row = tx
        .query_one(
            "SELECT status, first_seen_ms FROM webhook_deliveries WHERE event_id = ?",
            crate::db_params![key],
        )?
        .ok_or_else(|| WebhookDeliveryError::UnknownDelivery(event_id.to_owned()))?;
    let status: String = row.get(0)?;
    match status.as_str() {
        "done" => Ok(WebhookDeliveryObservation::Done),
        "processing" => Ok(WebhookDeliveryObservation::Processing {
            first_seen_ms: row.get(1)?,
        }),
        _ => Err(WebhookDeliveryError::InvalidStatus(status)),
    }
}

#[async_trait]
impl WebhookDeliveryStore for DatabaseWebhookDeliveryStore {
    async fn observe(
        &self,
        event_id: &WebhookEventId,
    ) -> Result<WebhookDeliveryObservation, WebhookDeliveryError> {
        self.observe_at(event_id, crate::time::now_ms()).await
    }

    async fn complete(&self, event_id: &WebhookEventId) -> Result<(), WebhookDeliveryError> {
        self.complete_at(event_id, crate::time::now_ms()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(raw: &str) -> TenantId {
        TenantId::parse(raw).expect("tenant id")
    }

    fn ev(id: &str) -> WebhookEventId {
        WebhookEventId::try_new(id).expect("valid test event id")
    }

    #[tokio::test]
    async fn processing_delivery_is_retried_and_attempt_count_increments() {
        let db = Database::in_memory("webhook-delivery-processing")
            .await
            .expect("in-memory database");
        let store = DatabaseWebhookDeliveryStore::new(db, tenant("a.example"));

        assert_eq!(
            store
                .observe_at(&ev("EV_processing"), 10)
                .await
                .expect("first observe"),
            WebhookDeliveryObservation::Processing { first_seen_ms: 10 }
        );
        assert_eq!(
            store
                .observe_at(&ev("EV_processing"), 20)
                .await
                .expect("retry observe"),
            WebhookDeliveryObservation::Processing { first_seen_ms: 10 }
        );
        assert_eq!(
            store
                .attempt_count(&ev("EV_processing"))
                .await
                .expect("attempt count"),
            Some(2)
        );
    }

    #[tokio::test]
    async fn completed_delivery_survives_store_reconstruction() {
        let db = Database::in_memory("webhook-delivery-restart")
            .await
            .expect("in-memory database");
        let first_store = DatabaseWebhookDeliveryStore::new(db.clone(), tenant("a.example"));
        assert_eq!(
            first_store
                .observe_at(&ev("EV_restart"), 30)
                .await
                .expect("observe"),
            WebhookDeliveryObservation::Processing { first_seen_ms: 30 }
        );
        first_store
            .complete(&ev("EV_restart"))
            .await
            .expect("complete");

        let restarted_store = DatabaseWebhookDeliveryStore::new(db, tenant("a.example"));
        assert_eq!(
            restarted_store
                .observe(&ev("EV_restart"))
                .await
                .expect("observe after restart"),
            WebhookDeliveryObservation::Done
        );
        assert_eq!(
            restarted_store
                .attempt_count(&ev("EV_restart"))
                .await
                .expect("attempt count"),
            Some(1),
            "done duplicates do not increment attempts"
        );
    }

    #[tokio::test]
    async fn observe_prunes_only_completed_rows_older_than_retention() {
        let db = Database::in_memory("webhook-delivery-prune")
            .await
            .expect("in-memory database");
        let store = DatabaseWebhookDeliveryStore::new(db, tenant("a.example"));
        store
            .observe_at(&ev("EV_old"), 0)
            .await
            .expect("observe old");
        store
            .complete_at(&ev("EV_old"), 1)
            .await
            .expect("complete old");
        store
            .observe_at(&ev("EV_processing"), DONE_RETENTION_MS + 1)
            .await
            .expect("observe processing");

        // Pruning is amortized to one observe per PRUNE_INTERVAL_MS, so
        // the triggering observe must land in a fresh interval slot.
        store
            .observe_at(&ev("EV_trigger"), DONE_RETENTION_MS + PRUNE_INTERVAL_MS + 2)
            .await
            .expect("trigger prune");

        assert_eq!(
            store
                .observe_at(&ev("EV_old"), DONE_RETENTION_MS + PRUNE_INTERVAL_MS + 3)
                .await
                .expect("re-observe expired delivery"),
            WebhookDeliveryObservation::Processing {
                first_seen_ms: DONE_RETENTION_MS + PRUNE_INTERVAL_MS + 3
            },
            "expired done row was deleted and can be inserted fresh"
        );
        assert_eq!(
            store
                .attempt_count(&ev("EV_processing"))
                .await
                .expect("processing attempt count"),
            Some(1),
            "processing rows are never pruned"
        );
    }

    #[tokio::test]
    async fn observe_prunes_processing_rows_older_than_a_day() {
        let db = Database::in_memory("webhook-delivery-processing-prune")
            .await
            .expect("in-memory database");
        let store = DatabaseWebhookDeliveryStore::new(db, tenant("a.example"));
        store
            .observe_at(&ev("EV_stuck_processing"), 0)
            .await
            .expect("seed processing row");

        store
            .observe_at(&ev("EV_trigger"), PROCESSING_RETENTION_MS + 1)
            .await
            .expect("trigger prune");

        assert_eq!(
            store
                .observe_at(&ev("EV_stuck_processing"), PROCESSING_RETENTION_MS + 2)
                .await
                .expect("re-observe pruned processing row"),
            WebhookDeliveryObservation::Processing {
                first_seen_ms: PROCESSING_RETENTION_MS + 2
            },
            "stale processing row was deleted and can be inserted fresh"
        );
        assert_eq!(
            store
                .attempt_count(&ev("EV_stuck_processing"))
                .await
                .expect("attempt count after prune"),
            Some(1)
        );
    }

    #[tokio::test]
    async fn tenants_sharing_a_database_do_not_share_deliveries() {
        let db = Database::in_memory("webhook-delivery-tenants")
            .await
            .expect("in-memory database");
        let a = DatabaseWebhookDeliveryStore::new(db.clone(), tenant("a.example"));
        let b = DatabaseWebhookDeliveryStore::new(db, tenant("b.example"));

        assert_eq!(
            a.observe_at(&ev("EV_shared"), 40).await.expect("a observe"),
            WebhookDeliveryObservation::Processing { first_seen_ms: 40 }
        );
        a.complete_at(&ev("EV_shared"), 45)
            .await
            .expect("a complete");
        assert_eq!(
            b.observe_at(&ev("EV_shared"), 50).await.expect("b observe"),
            WebhookDeliveryObservation::Processing { first_seen_ms: 50 },
            "the same event id is new to a tenant that has not seen it"
        );
        assert_eq!(
            a.observe_at(&ev("EV_shared"), 60).await.expect("a again"),
            WebhookDeliveryObservation::Done
        );
        assert_eq!(
            b.status(&ev("EV_shared")).await.expect("b status"),
            Some(WebhookDeliveryObservation::Processing { first_seen_ms: 50 })
        );
    }
}
