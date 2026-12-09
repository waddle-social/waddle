//! Retain the audit trails in the databases of the tenants that own them.
//!
//! Each tenant keeps its trail, call and moderation records alike, for the
//! days its manifest sets (`calls.auditRetentionDays`), else for the
//! deployment's default, and never for less than the deployment's minimum
//! ([`AuditRetention`], `docs/operations/tenant-calls.md`).

use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use waddle_broker_core::identity::TenantId;

use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_calls::whole_number_var;

const DEFAULT_DAYS_ENV: &str = "WADDLE_AUDIT_RETENTION_DEFAULT_DAYS";
const MINIMUM_DAYS_ENV: &str = "WADDLE_AUDIT_RETENTION_MIN_DAYS";
const DEFAULT_RETENTION_DAYS: u32 = 365;
const MINIMUM_RETENTION_DAYS: u32 = 30;
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const ROWS_PER_BATCH: u32 = 512;
const BATCHES_PER_TENANT_PER_TICK: usize = 4;
const BATCHES_PER_TICK: usize = 64;

/// The deployment's audit retention: what a tenant that sets none gets, and
/// the least any tenant can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditRetention {
    default_days: u32,
    minimum_days: u32,
}

impl Default for AuditRetention {
    fn default() -> Self {
        Self {
            default_days: DEFAULT_RETENTION_DAYS,
            minimum_days: MINIMUM_RETENTION_DAYS,
        }
    }
}

impl AuditRetention {
    /// The deployment's retention from the environment. An unset variable
    /// keeps its built-in value; a value that is not a whole number of at
    /// least 1, or a default below the minimum, fails startup.
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name))
    }

    fn from_vars(var: impl Fn(&str) -> Result<String, std::env::VarError>) -> anyhow::Result<Self> {
        let days = |name, unset| whole_number_var(&var, name, 1).map(|set| set.unwrap_or(unset));
        let retention = Self {
            default_days: days(DEFAULT_DAYS_ENV, DEFAULT_RETENTION_DAYS)?,
            minimum_days: days(MINIMUM_DAYS_ENV, MINIMUM_RETENTION_DAYS)?,
        };
        anyhow::ensure!(
            retention.default_days >= retention.minimum_days,
            "{DEFAULT_DAYS_ENV} ({}) must not be below {MINIMUM_DAYS_ENV} ({})",
            retention.default_days,
            retention.minimum_days,
        );
        Ok(retention)
    }

    /// The days a tenant's trail is kept: `tenant_days` (its manifest's
    /// setting) or the default, raised to the minimum.
    fn days_for(self, tenant_days: Option<u32>) -> u32 {
        tenant_days
            .unwrap_or(self.default_days)
            .max(self.minimum_days)
    }

    /// Records that occurred before this instant are past the tenant's
    /// retention at `now_ms`.
    fn cutoff_ms(self, now_ms: i64, tenant_days: Option<u32>) -> i64 {
        let kept = chrono::Duration::days(i64::from(self.days_for(tenant_days)));
        now_ms.saturating_sub(kept.num_milliseconds())
    }
}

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
    let app = &state.deps.app_state;
    let retention = app.audit_retention();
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
            // Read before every batch, so a manifest reload applies to the
            // existing records at once. A reload takes a tenant out of the
            // routing table before its services are evicted; its own days
            // are then unknown and the default could be shorter, so its
            // trail is left alone.
            let Some(tenant_days) = app.tenant_resolver.active_audit_retention_days(&tenant_id)
            else {
                break;
            };
            let cutoff = retention.cutoff_ms(now_ms, tenant_days);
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
        sweep, sweep_interval, AuditRetention, BATCHES_PER_TENANT_PER_TICK, BATCHES_PER_TICK,
        DEFAULT_DAYS_ENV, MINIMUM_DAYS_ENV, ROWS_PER_BATCH, SWEEP_INTERVAL,
    };
    use crate::audit_trail::{
        AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailStore, CallAuditEvent, SfuId,
    };
    use crate::db::Database;
    use crate::server::routes::websocket::WebSocketState;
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
        manifest_keeping(tenant_id, None)
    }

    fn manifest_keeping(tenant_id: &str, audit_retention_days: Option<u32>) -> TenantManifestSpec {
        let mut manifest = serde_json::json!({
            "tenantId": tenant_id,
            "admins": [format!("admin@{tenant_id}")],
            "hostnames": [tenant_id],
        });
        if let Some(days) = audit_retention_days {
            manifest["calls"] = serde_json::json!({ "auditRetentionDays": days });
        }
        serde_json::from_value(manifest).expect("manifest")
    }

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    fn retention_from(
        default: Option<&str>,
        minimum: Option<&str>,
    ) -> anyhow::Result<AuditRetention> {
        AuditRetention::from_vars(|name| {
            match name {
                DEFAULT_DAYS_ENV => default,
                MINIMUM_DAYS_ENV => minimum,
                other => panic!("unexpected variable {other}"),
            }
            .map(str::to_owned)
            .ok_or(std::env::VarError::NotPresent)
        })
    }

    #[test]
    fn a_tenant_keeps_its_own_days_else_the_default_and_never_less_than_the_minimum() {
        let unset = retention_from(None, None).expect("unset");
        assert_eq!(unset, AuditRetention::default());
        assert_eq!(unset.days_for(None), 365);
        assert_eq!(unset.days_for(Some(90)), 90);
        assert_eq!(unset.days_for(Some(1000)), 1000);
        assert_eq!(unset.days_for(Some(7)), 30);

        let set = retention_from(Some("180"), Some("60")).expect("set");
        assert_eq!(set.days_for(None), 180);
        assert_eq!(set.days_for(Some(59)), 60);
        assert_eq!(set.days_for(Some(61)), 61);
        assert_eq!(set.cutoff_ms(100 * DAY_MS, Some(61)), 39 * DAY_MS);
    }

    #[test]
    fn deployment_retention_that_is_not_whole_days_or_defaults_below_the_minimum_is_refused() {
        for (default, minimum) in [
            (Some("0"), None),
            (Some("a year"), None),
            (Some(""), None),
            (None, Some("0")),
            (None, Some("-1")),
            (Some("29"), None),
            (Some("90"), Some("91")),
            (None, Some("366")),
        ] {
            assert!(
                retention_from(default, minimum).is_err(),
                "{default:?} {minimum:?}"
            );
        }
        assert!(retention_from(Some("90"), Some("90")).is_ok());
    }

    async fn seed(db: &Database, old_rows: usize, cutoff: i64) {
        crate::test_support::commit_in(db, move |tx| {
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
                AuditTrailStore::append(tx, &record).expect("append");
            }
        })
        .await;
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
        let age = 365 * DAY_MS;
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

    /// A state serving `tenants`, each on a database of its own, with the
    /// days its manifest keeps its audit trail.
    async fn state_with_own_databases(
        tenants: &[(&str, Option<u32>)],
    ) -> (Arc<WebSocketState>, Vec<TenantManifestSpec>, Vec<Database>) {
        let manifests: Vec<_> = tenants
            .iter()
            .map(|(tenant, days)| manifest_keeping(tenant, *days))
            .collect();
        let state = websocket_state_with_tenants(&manifests).await;
        let app = &state.deps.app_state;
        let mut databases = Vec::new();
        for (tenant, _) in tenants {
            let database = Database::in_memory(&format!("retention-days-{tenant}"))
                .await
                .expect("database");
            let services = TenantServices::from_database(
                database.clone(),
                SharedNodeIdentity::new(NodeIdentity::local()),
            )
            .expect("tenant services");
            app.tenant_services
                .write()
                .expect("tenant map")
                .insert(TenantId::parse(tenant).expect("tenant"), Arc::new(services));
            databases.push(database);
        }
        app.reconcile_tenant_runtimes();
        (state, manifests, databases)
    }

    #[tokio::test]
    async fn sweep_uses_the_retention_the_deployment_installed() {
        let (state, _, databases) = state_with_own_databases(&[
            ("tenant-plain.test", None),
            ("tenant-under.test", Some(40)),
        ])
        .await;
        state
            .deps
            .app_state
            .install_audit_retention(AuditRetention {
                default_days: 60,
                minimum_days: 50,
            })
            .expect("install");
        let now = 1_000 * DAY_MS;
        for database in &databases {
            for days in [50, 60] {
                seed(database, 1, now - days * DAY_MS).await;
            }
        }

        sweep(
            &state,
            now,
            &CancellationToken::new(),
            &mut None,
            BATCHES_PER_TICK,
        )
        .await;

        assert_eq!(count(&databases[0]).await, 3, "the default keeps 60 days");
        assert_eq!(count(&databases[1]).await, 1, "the minimum keeps 50 days");
    }

    #[tokio::test]
    async fn sweep_keeps_each_tenant_its_own_days_and_no_tenant_less_than_the_minimum() {
        let (state, manifests, databases) = state_with_own_databases(&[
            ("tenant-default.test", None),
            ("tenant-short.test", Some(90)),
            ("tenant-under.test", Some(1)),
        ])
        .await;
        let app = &state.deps.app_state;
        let now = 1_000 * DAY_MS;
        // In every trail: one record just past each of 30, 90 and 365 days
        // old, and one exactly that old.
        for database in &databases {
            for days in [30, 90, 365] {
                seed(database, 1, now - days * DAY_MS).await;
            }
        }

        let stop = CancellationToken::new();
        sweep(&state, now, &stop, &mut None, BATCHES_PER_TICK).await;

        let [default, short, under] = databases.as_slice() else {
            panic!("three databases");
        };
        assert_eq!(count(default).await, 5, "the default keeps 365 days");
        assert_eq!(count(short).await, 3, "its manifest keeps 90 days");
        assert_eq!(
            count(under).await,
            1,
            "a setting under the minimum keeps the minimum's 30 days"
        );

        // A reload that shortens a tenant's retention applies to its
        // existing records at the next pass.
        let mut shortened = manifests.clone();
        shortened[0] = manifest_keeping("tenant-default.test", Some(90));
        app.tenant_resolver.replace_table(
            app.tenant_resolver
                .build_table(&shortened)
                .expect("routing table"),
        );
        sweep(&state, now, &stop, &mut None, BATCHES_PER_TICK).await;
        assert_eq!(count(default).await, 3);

        // A tenant a reload took out of the routing table, whose services
        // are not evicted yet, keeps its whole trail.
        seed(default, 0, now - 400 * DAY_MS).await;
        let remaining = app
            .tenant_resolver
            .build_table(&manifests[1..])
            .expect("routing table");
        app.tenant_resolver.replace_table(remaining);
        sweep(&state, now, &stop, &mut None, BATCHES_PER_TICK).await;
        assert_eq!(count(default).await, 4);
    }
}
