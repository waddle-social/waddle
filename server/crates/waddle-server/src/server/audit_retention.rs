//! Retain the audit trails in the databases of the tenants that own them.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use waddle_broker_core::identity::TenantId;

use crate::server::routes::websocket::WebSocketState;

/// Until #3334 supplies the effective per-tenant retention, both kinds of
/// audit records use the deployment default (one year).
const DEFAULT_RETENTION_DAYS: i64 = 365;
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const ROWS_PER_BATCH: u32 = 512;
const BATCHES_PER_TENANT_PER_TICK: usize = 4;
const BATCHES_PER_TICK: usize = 64;

fn sweep_interval() -> Interval {
    // Delay the first pass so startup never immediately competes with a
    // potentially large retention backlog for the tenant database writers.
    let mut ticker = tokio::time::interval_at(Instant::now() + SWEEP_INTERVAL, SWEEP_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker
}

pub(crate) fn spawn(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let stop = websocket_state.deps.shutdown.stop_token();
    tokio::spawn(async move {
        let mut ticker = sweep_interval();
        let mut cursor = None;
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = ticker.tick() => {
                    let Some(state) = weak_state.upgrade() else {
                        break;
                    };
                    sweep(&state, crate::time::now_ms(), &stop, &mut cursor, BATCHES_PER_TICK).await;
                }
            }
        }
    });
}

async fn sweep(
    state: &WebSocketState,
    now_ms: i64,
    stop: &CancellationToken,
    cursor: &mut Option<TenantId>,
    mut remaining_batches: usize,
) {
    let cutoff =
        now_ms.saturating_sub(chrono::Duration::days(DEFAULT_RETENTION_DAYS).num_milliseconds());
    let app = &state.deps.app_state;
    // An overall budget bounds even deployments with many tenants. Resume
    // after the last visited tenant, in canonical ID order, next tick so a
    // busy tenant cannot starve the rest. A removed cursor remains an
    // ordering position, not a reference to a retired runtime.
    let mut tenants = app.tenant_runtimes.tenant_ids();
    tenants.sort_unstable();
    if let Some(last) = cursor.as_ref() {
        let next = tenants.partition_point(|tenant| tenant <= last);
        tenants.rotate_left(next);
    }
    for tenant_id in tenants {
        if stop.is_cancelled() || remaining_batches == 0 {
            break;
        }
        *cursor = Some(tenant_id.clone());
        let Some(runtime) = app.tenant_runtime(&tenant_id) else {
            continue;
        };
        // Do not retarget an absent tenant's audit trail to the deployment or
        // default tenant. Only actually provisioned, own databases are swept.
        let Some(services) = runtime.own_services() else {
            continue;
        };
        let mut total = 0;
        for _ in 0..BATCHES_PER_TENANT_PER_TICK {
            // An eviction can remove the services before reconciling the
            // runtime map. Recheck both before starting every batch and
            // never follow a replacement runtime midway through the pass.
            if stop.is_cancelled()
                || remaining_batches == 0
                || !app.tenant_services.read().is_ok_and(|owned| {
                    owned
                        .get(&tenant_id)
                        .is_some_and(|current| Arc::ptr_eq(current, services))
                })
                || !app
                    .tenant_runtime(&tenant_id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &runtime))
            {
                break;
            }
            remaining_batches -= 1;
            let batch = services
                .audit_trail
                .prune_batch_before(cutoff, ROWS_PER_BATCH)
                .await;
            // A full batch may leave more work. The connection guard is
            // already released; yield before considering another.
            tokio::task::yield_now().await;
            match batch {
                Ok(count) => {
                    total += count;
                    if count < u64::from(ROWS_PER_BATCH) {
                        break;
                    }
                }
                Err(error) => {
                    warn!(tenant = %tenant_id, error = %error, "audit retention: sweep failed; will retry next tick");
                    break;
                }
            }
        }
        if total > 0 {
            debug!(tenant = %tenant_id, count = total, "audit retention: pruned expired records");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;
    use waddle_broker_core::identity::TenantId;
    use waddle_sfu::CallId;
    use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};

    use super::{
        sweep, sweep_interval, BATCHES_PER_TENANT_PER_TICK, BATCHES_PER_TICK,
        DEFAULT_RETENTION_DAYS, ROWS_PER_BATCH, SWEEP_INTERVAL,
    };
    use crate::audit_trail::{
        AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailStore, CallAuditEvent, SfuId,
    };
    use crate::db::Database;
    use crate::server::tenancy_bootstrap::TenantManifestSpec;
    use crate::server::tenant_services::TenantServices;
    use crate::test_support::websocket_state_with_tenants;

    #[tokio::test(start_paused = true)]
    async fn first_sweep_is_delayed_by_a_full_interval() {
        let started = Instant::now();
        let mut ticker = sweep_interval();
        assert_eq!(ticker.tick().await, started + SWEEP_INTERVAL);
        assert!(Instant::now() >= started + SWEEP_INTERVAL);
    }

    fn manifest(tenant_id: &str) -> TenantManifestSpec {
        serde_json::from_value(serde_json::json!({
            "tenantId": tenant_id,
            "admins": [format!("admin@{tenant_id}")],
            "hostnames": [tenant_id],
        }))
        .expect("manifest")
    }

    async fn seed(db: &Database, old_rows: usize, cutoff: i64) {
        let mut tx = db.begin().await.expect("seed transaction");
        for occurred_at in std::iter::repeat_n(cutoff - 1, old_rows).chain([cutoff]) {
            let record = AuditRecord::new_call(
                occurred_at,
                CallId::try_new("alice@example.com::retention-test").expect("call"),
                None,
                CallAuditEvent::Started {
                    actor: AuditActor::Service(AuditService::SignalingCleanup),
                    sfu: SfuId::from_uuid(Uuid::from_u128(42)),
                    result: AuditResult::Succeeded,
                },
            )
            .expect("record");
            AuditTrailStore::append(&mut tx, &record)
                .await
                .expect("append");
        }
        tx.commit().await.expect("seed commit");
    }

    async fn count(db: &Database) -> i64 {
        let conn = db.guard().await.expect("connection");
        let mut rows = conn
            .query("SELECT count(*) FROM audit_records", ())
            .await
            .expect("query");
        rows.next()
            .await
            .expect("read")
            .expect("row")
            .get(0)
            .expect("count")
    }

    #[tokio::test]
    async fn sweep_limits_work_per_tenant_and_skips_unowned_or_evicted_databases() {
        let state =
            websocket_state_with_tenants(&[manifest("tenant-a.test"), manifest("tenant-b.test")])
                .await;
        let app = &state.deps.app_state;
        let a = TenantId::parse("tenant-a.test").expect("tenant A");
        let b = TenantId::parse("tenant-b.test").expect("tenant B");
        let a_db = Database::in_memory("retention-owner-a")
            .await
            .expect("database A");
        let b_db = Database::in_memory("retention-owner-b")
            .await
            .expect("database B");
        let shared = app.db_pool.global();
        // Install separate services directly as a fixture, then publish their
        // runtime map using the same reconciliation as deployment.
        for (tenant, database) in [(&a, &a_db), (&b, &b_db)] {
            let services = TenantServices::from_database(
                database.clone(),
                SharedNodeIdentity::new(NodeIdentity::local()),
            )
            .expect("tenant services");
            app.tenant_services
                .write()
                .expect("tenant map")
                .insert(tenant.clone(), Arc::new(services));
        }
        app.reconcile_tenant_runtimes();
        let age = chrono::Duration::days(DEFAULT_RETENTION_DAYS).num_milliseconds();
        let cutoff = 1_000;
        let now = cutoff + age;
        let budget = ROWS_PER_BATCH as usize * BATCHES_PER_TENANT_PER_TICK;
        seed(&a_db, budget + 1, cutoff).await;
        seed(&b_db, budget + 1, cutoff).await;
        seed(shared, 1, cutoff).await;
        let stop = CancellationToken::new();
        let mut cursor = None;
        // Force the global budget to be exhausted by tenant A on the first
        // tick; tenant B is visited first next tick, not starved by A.
        sweep(&state, now, &stop, &mut cursor, BATCHES_PER_TENANT_PER_TICK).await;
        assert_eq!(count(&b_db).await, (budget + 2) as i64);
        assert_eq!(count(&a_db).await, 2);
        sweep(&state, now, &stop, &mut cursor, BATCHES_PER_TENANT_PER_TICK).await;
        assert_eq!(
            count(&a_db).await,
            2,
            "exact cutoff plus one old row remain"
        );
        assert_eq!(
            count(&b_db).await,
            2,
            "a tenant backlog cannot consume another tenant's budget"
        );
        assert_eq!(
            count(shared).await,
            2,
            "default shared database is not swept"
        );

        // Taking services precedes runtime reconciliation during eviction;
        // even an extant runtime must not keep issuing retention batches.
        app.take_tenant_services(&b).expect("evict tenant B");
        sweep(&state, now, &stop, &mut cursor, BATCHES_PER_TICK).await;
        assert_eq!(count(&a_db).await, 1);
        assert_eq!(count(&b_db).await, 2, "evicted database remains unchanged");
        assert_eq!(count(shared).await, 2);
        let records = AuditTrailStore::new(a_db.clone())
            .read_call_lifecycle(10)
            .await
            .expect("retained");
        assert_eq!(records[0].occurred_at_ms(), cutoff);

        seed(&a_db, 1, cutoff).await;
        stop.cancel();
        sweep(&state, now, &stop, &mut cursor, BATCHES_PER_TICK).await;
        assert_eq!(count(&a_db).await, 3, "shutdown forbids further batches");
    }
}
