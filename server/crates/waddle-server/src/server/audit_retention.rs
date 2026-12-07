//! Retain the audit trails in the databases of the tenants that own them.

use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, warn};

use crate::server::routes::websocket::WebSocketState;

/// Until #3334 supplies the effective per-tenant retention, both kinds of
/// audit records use the deployment default (one year).
const DEFAULT_RETENTION_DAYS: i64 = 365;
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub(crate) fn spawn(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            sweep(&state, crate::time::now_ms()).await;
        }
    });
}

async fn sweep(state: &WebSocketState, now_ms: i64) {
    let cutoff =
        now_ms.saturating_sub(chrono::Duration::days(DEFAULT_RETENTION_DAYS).num_milliseconds());
    let app = &state.deps.app_state;
    for tenant_id in app.tenant_runtimes.tenant_ids() {
        let Some(runtime) = app.tenant_runtime(&tenant_id) else {
            continue;
        };
        // Do not retarget an absent tenant's audit trail to the deployment or
        // default tenant. Only actually provisioned, own databases are swept.
        let Some(services) = runtime.own_services() else {
            continue;
        };
        match services.audit_trail.prune_before(cutoff).await {
            Ok(count) if count > 0 => {
                debug!(tenant = %tenant_id, count, "audit retention: pruned expired records");
            }
            Ok(_) => {}
            Err(error) => {
                warn!(tenant = %tenant_id, error = %error, "audit retention: sweep failed; will retry next tick");
            }
        }
    }
}
