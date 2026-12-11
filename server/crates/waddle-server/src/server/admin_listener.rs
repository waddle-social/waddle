//! The in-cluster admin listener (`WADDLE_ADMIN_ADDR`).
//!
//! The public listener is reachable through the gateway, so operational state
//! the operator needs is served here instead: a second port that is published
//! only on a cluster-internal Service, and not at all unless the address is
//! set. It answers one question the operator cannot learn from the manifests
//! it projected: which of them this process actually serves. A tenant whose
//! database failed to provision or attest is disabled alone, and without this
//! the operator reports it Ready.
//!
//! `GET /tenants` returns the served tenant ids and, once SFU setup has
//! completed, their companion observations. Never accounts, rooms or secrets.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;

use super::tenant_companions::{self, CompanionReport, SharedSfuSlot};
use super::tenant_routing::TenantHostResolver;

/// Names the address the admin listener binds. Unset: no admin listener.
pub const ADMIN_ADDR_ENV: &str = "WADDLE_ADMIN_ADDR";

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ServingTenants {
    serving: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    companions: Option<BTreeMap<TenantId, CompanionReport>>,
}

#[derive(Clone)]
struct AdminState {
    resolver: Arc<TenantHostResolver>,
    shared: SharedSfuSlot,
}

fn serving(state: &AdminState) -> ServingTenants {
    let fallback = state.resolver.fallback_tenant();
    let table = state.resolver.snapshot().ok();
    let tenants = table
        .as_ref()
        .filter(|_| state.resolver.is_multi_tenant())
        .map_or_else(
            || vec![fallback.clone()],
            |table| table.served_tenants(&fallback),
        );
    let mut serving: Vec<String> = tenants
        .iter()
        .map(|tenant| tenant.tenant_id.to_string())
        .collect();
    serving.sort();
    let companions = state.shared.get().and_then(|shared| {
        table
            .as_ref()
            .and_then(|table| tenant_companions::reports(table, &tenants, shared.as_ref()))
    });
    ServingTenants {
        serving,
        companions,
    }
}

async fn tenants(State(state): State<AdminState>) -> Json<ServingTenants> {
    Json(serving(&state))
}

fn router(state: AdminState) -> Router {
    Router::new()
        .route("/tenants", get(tenants))
        .with_state(state)
}

/// Bind the admin listener when `WADDLE_ADMIN_ADDR` is set and serve until
/// `stop` fires. A bad address or a bind failure is logged and the listener
/// is skipped: it must not take the server down.
pub async fn spawn_from_env(
    resolver: Arc<TenantHostResolver>,
    shared: SharedSfuSlot,
    stop: CancellationToken,
) {
    let Some(raw) = std::env::var(ADMIN_ADDR_ENV)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
    else {
        return;
    };
    let address: SocketAddr = match raw.parse() {
        Ok(address) => address,
        Err(error) => {
            warn!(%error, "{ADMIN_ADDR_ENV} is not a socket address; no admin listener");
            return;
        }
    };
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            warn!(%error, %address, "admin listener could not bind");
            return;
        }
    };
    info!(%address, "Bound admin listener");
    tokio::spawn(async move {
        let served = axum::serve(listener, router(AdminState { resolver, shared }))
            .with_graceful_shutdown(async move { stop.cancelled().await });
        if let Err(error) = served.await {
            warn!(%error, "admin listener stopped");
        }
    });
}

/// Serialize the same admin report used by the operator, without binding a listener.
#[cfg(feature = "test-support")]
pub fn companion_report_for_test(
    resolver: Arc<TenantHostResolver>,
    shared: Option<Arc<waddle_sfu::TenantSfu>>,
) -> Result<serde_json::Value, serde_json::Error> {
    let state = AdminState {
        resolver,
        shared: Arc::new(std::sync::OnceLock::from(shared)),
    };
    serde_json::to_value(serving(&state))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn reports_the_served_tenants_by_id_only() {
        let fallback = crate::server::tenant_routing::ResolvedTenant::from_static_defaults(
            waddle_broker_core::identity::TenantId::parse("example.com").expect("tenant id"),
            "http://example.com",
            &url::Url::parse("ws://example.com/ws").expect("ws url"),
            jid::DomainPart::from_str("example.com").expect("domain"),
            jid::DomainPart::from_str("muc.example.com").expect("muc domain"),
            jid::BareJid::from_str("spaces.example.com").expect("spaces jid"),
            crate::server::tenant_admins::TenantAdmins::none(
                &jid::DomainPart::from_str("example.com").expect("domain"),
            ),
        )
        .expect("fallback tenant");
        let resolver = Arc::new(TenantHostResolver::single_tenant(fallback));
        let response = router(AdminState {
            resolver,
            shared: Arc::new(std::sync::OnceLock::new()),
        })
        .oneshot(
            Request::builder()
                .uri("/tenants")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
        assert_eq!(response.status(), 200);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body");
        assert_eq!(&body[..], br#"{"serving":["example.com"]}"#);
    }
}
