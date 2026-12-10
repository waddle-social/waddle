//! Write changes to each tenant's call settings to its audit trail.
//!
//! A pass compares the settings in force for every tenant that has its own
//! database with those its trail last recorded
//! ([`AuditTrailStore::record_call_settings`](crate::audit_trail::AuditTrailStore::record_call_settings)).
//! It runs at startup, whenever a routing table is published (a manifest
//! reload) and hourly, so a tenant whose database opened after its manifest
//! was accepted is still compared.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::server::routes::websocket::WebSocketState;

const PASS_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub(crate) fn spawn(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let stop = websocket_state.deps.shutdown.stop_token();
    let mut tables = websocket_state
        .deps
        .app_state
        .tenant_resolver
        .subscribe_table_updates();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(PASS_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            // The first tick completes at once: the pass at startup.
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                changed = tables.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = ticker.tick() => {}
            }
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            record_changes(&state, crate::time::now_ms()).await;
        }
    });
}

/// One pass over the tenants with a database of their own. A tenant that is
/// not active, or whose `calls` block is refused, has no settings in force
/// and is skipped; what it last recorded stays.
pub(crate) async fn record_changes(state: &WebSocketState, now_ms: i64) {
    let app = &state.deps.app_state;
    // The databases, not the runtimes: a reload opens a new tenant's database
    // before it publishes the table naming it, and the runtime is built only
    // when the reconciler wakes on that publish, perhaps after this pass.
    for (tenant_id, services) in app.tenant_own_services() {
        let Some(settings) = app.tenant_resolver.call_settings(&tenant_id) else {
            continue;
        };
        match services
            .audit_trail
            .record_call_settings(&settings, now_ms)
            .await
        {
            Ok(changes) if changes.is_empty() => {}
            Ok(changes) => {
                info!(tenant = %tenant_id, count = changes.len(), "call settings: recorded changes in the audit trail");
            }
            Err(error) => {
                warn!(tenant = %tenant_id, error = %error, "call settings: could not record changes; will retry next pass");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use waddle_broker_core::identity::TenantId;
    use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};

    use super::record_changes;
    use crate::audit_trail::AuditTrailStore;
    use crate::db::Database;
    use crate::server::tenancy_bootstrap::TenantManifestSpec;
    use crate::server::tenant_call_settings::CallSettingChange;
    use crate::server::tenant_services::TenantServices;
    use crate::test_support::websocket_state_with_tenants;

    fn manifest(tenant_id: &str, calls: serde_json::Value) -> TenantManifestSpec {
        serde_json::from_value(serde_json::json!({
            "tenantId": tenant_id,
            "admins": [format!("admin@{tenant_id}")],
            "hostnames": [tenant_id],
            "calls": calls,
        }))
        .expect("manifest")
    }

    /// A reload registers a new tenant's database before it publishes the
    /// table naming it, so the tenant's runtime may not exist yet when the
    /// pass that follows the reload runs.
    #[tokio::test]
    async fn a_tenant_whose_runtime_is_not_built_yet_is_still_compared() {
        let tenant = "tenant-a.test";
        let state = websocket_state_with_tenants(&[manifest(tenant, serde_json::json!({}))]).await;
        let app = &state.deps.app_state;
        let database = Database::in_memory("call-settings-unreconciled")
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

        record_changes(&state, 10).await;
        let (table, rejected) = app.tenant_resolver.build_table_isolated(&[manifest(
            tenant,
            serde_json::json!({"guestsEnabled": false}),
        )]);
        assert!(rejected.is_empty());
        app.tenant_resolver.replace_table(table);
        record_changes(&state, 20).await;

        let recorded = AuditTrailStore::new(database)
            .read_call_setting_changes(10)
            .await
            .expect("read")
            .into_iter()
            .map(|record| (record.occurred_at_ms, record.change))
            .collect::<Vec<_>>();
        assert_eq!(
            recorded,
            [(
                20,
                CallSettingChange::GuestsEnabled {
                    old: true,
                    new: false,
                },
            )]
        );
    }

    #[tokio::test]
    async fn a_reload_that_changes_a_tenants_settings_is_recorded_in_that_tenants_trail() {
        let before = [
            manifest("tenant-a.test", serde_json::json!({})),
            manifest("tenant-b.test", serde_json::json!({})),
        ];
        let state = websocket_state_with_tenants(&before).await;
        let app = &state.deps.app_state;
        let mut trails = Vec::new();
        for tenant in ["tenant-a.test", "tenant-b.test"] {
            let database = Database::in_memory(&format!("call-settings-{tenant}"))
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
            trails.push(AuditTrailStore::new(database));
        }
        app.reconcile_tenant_runtimes();
        let changes = |trail: AuditTrailStore| async move {
            trail
                .read_call_setting_changes(10)
                .await
                .expect("read")
                .into_iter()
                .map(|record| (record.occurred_at_ms, record.change))
                .collect::<Vec<_>>()
        };

        // The settings a tenant starts with are no change.
        record_changes(&state, 10).await;
        assert!(changes(trails[0].clone()).await.is_empty());

        let reload = |calls: serde_json::Value| {
            let (table, rejected) = app
                .tenant_resolver
                .build_table_isolated(&[manifest("tenant-a.test", calls), before[1].clone()]);
            app.tenant_resolver.replace_table(table);
            rejected.len()
        };
        assert_eq!(reload(serde_json::json!({"guestsEnabled": false})), 0);
        record_changes(&state, 20).await;
        record_changes(&state, 21).await;
        let guests_off = (
            20,
            CallSettingChange::GuestsEnabled {
                old: true,
                new: false,
            },
        );
        assert_eq!(
            changes(trails[0].clone()).await,
            std::slice::from_ref(&guests_off)
        );

        // A refused block has no settings in force: nothing is recorded, and
        // the change is named against the last settings that were.
        assert_eq!(
            reload(serde_json::json!({"guestsEnabled": true, "auditRetentionDays": 1})),
            1
        );
        record_changes(&state, 30).await;
        assert_eq!(
            changes(trails[0].clone()).await,
            std::slice::from_ref(&guests_off)
        );
        assert_eq!(reload(serde_json::json!({"auditRetentionDays": 400})), 0);
        record_changes(&state, 40).await;
        // The two records of one pass have no order between them.
        let recorded = changes(trails[0].clone()).await;
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[2], guests_off);
        for change in [
            CallSettingChange::GuestsEnabled {
                old: false,
                new: true,
            },
            CallSettingChange::AuditRetentionDays { old: 365, new: 400 },
        ] {
            assert!(recorded[..2].contains(&(40, change.clone())), "{change:?}");
        }
        assert!(
            changes(trails[1].clone()).await.is_empty(),
            "another tenant's trail is untouched"
        );
    }
}
