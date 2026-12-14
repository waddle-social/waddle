//! Webhook verification with dedicated SFUs: each delivery is verified with
//! the secret selected by its issuer, then scoped to the owning SFU.

use std::path::Path;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{
    ApiKey, ApiSecret, DedicatedSfus, LiveKitSfu, SfuConfig, SfuRouter, SfuService, TenantSfu,
    TurnHost, TurnSharedSecret, WebsocketUrl,
};

use super::tests::signed_webhook_headers_for;
use super::{livekit_webhook_handler, WebSocketState};
use crate::db::{DatabaseConfig, DatabasePool};
use crate::server::routes::webhook_delivery::{WebhookDeliveryObservation, WebhookEventId};
use crate::server::routes::websocket::test_state::{
    create_test_websocket_state_with_ingress_factory, empty_extension_manager, TestStateOverrides,
};
use crate::server::tenancy_bootstrap::TenantManifestSpec;
use crate::server::tenant_routing::TenantHostResolver;
use crate::server::tenant_sfu::TenantSfuEnvironment;
use crate::server::AppState;

const SHARED_SECRET: &str = "shared-api-secret-0123456789-abcdef";
const A_SECRET: &str = "tenant-a-api-secret-0123456789-abcd";
const C_SECRET: &str = "tenant-c-api-secret-0123456789-abcd";

fn manifest(tenant_id: &str, dedicated: bool) -> TenantManifestSpec {
    let mut body = json!({ "tenantId": tenant_id, "admins": [], "hostnames": [tenant_id] });
    if dedicated {
        body["calls"] = json!({"sfu": {
            "wsUrl": format!("wss://livekit.{tenant_id}"),
            "apiKey": format!("API-{tenant_id}"),
            "webhookApiKey": format!("hook-{tenant_id}"),
            "apiSecretFile": "api-secret",
            "turnHost": format!("turn.{tenant_id}"),
            "turnSharedSecretFile": "turn-secret",
        }});
    }
    serde_json::from_value(body).expect("manifest")
}

fn write_secrets(dir: &Path, tenant: &str, secret: &str) {
    let tenant_dir = dir.join(tenant);
    std::fs::create_dir_all(&tenant_dir).expect("tenant dir");
    std::fs::write(tenant_dir.join("api-secret"), secret).expect("api secret");
    std::fs::write(tenant_dir.join("turn-secret"), "turn-secret-value").expect("turn secret");
}

/// `a.test` and `c.test` run dedicated SFUs, `b.test` the shared one.
async fn state() -> (Arc<WebSocketState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    write_secrets(dir.path(), "a.test", A_SECRET);
    write_secrets(dir.path(), "c.test", C_SECRET);
    let db_pool = DatabasePool::try_new(DatabaseConfig::default())
        .await
        .expect("db pool");
    let mut app_state = AppState::new(Arc::new(db_pool));
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        app_state.tenant_resolver.fallback_tenant(),
        &[
            manifest("a.test", true),
            manifest("b.test", false),
            manifest("c.test", true),
        ],
        TenantSfuEnvironment::new(Some(dir.path().to_path_buf())),
        crate::server::tenant_call_settings::DeploymentCallSettings::default(),
    );
    assert!(rejected.is_empty(), "{rejected:?}");
    let resolver = Arc::new(resolver);
    app_state.tenant_resolver = Arc::clone(&resolver);
    app_state.reconcile_tenant_runtimes();
    let app_state = Arc::new(app_state);

    let secret = ApiSecret::from_text(SHARED_SECRET).expect("secret");
    let shared = Arc::new(
        LiveKitSfu::try_new(SfuConfig {
            api_key: ApiKey::new("API-shared"),
            api_secret: secret.clone(),
            webhook_api_key: None,
            webhook_secret: secret,
            ws_url: WebsocketUrl::try_new("wss://livekit.shared.test".parse().expect("url"))
                .expect("ws url"),
            turn_host: TurnHost::new("turn.shared.test"),
            turn_tls_port: 443,
            turn_udp_port: 3478,
            turn_shared_secret: TurnSharedSecret::from_text("shared-turn"),
            token_ttl: chrono::Duration::seconds(600),
            turn_ttl: chrono::Duration::seconds(3600),
        })
        .expect("shared SFU"),
    );
    let router: Arc<dyn SfuService> = Arc::new(SfuRouter::new(
        Some(TenantSfu::new(shared)),
        resolver as Arc<dyn DedicatedSfus>,
    ));
    let state = create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(Arc::clone(&app_state.db_pool)),
            app_state: Some(app_state),
            call_sfu: Some(router),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await;
    (state, dir)
}

async fn deliver(
    state: &Arc<WebSocketState>,
    secret: &str,
    event_id: &str,
    room: &str,
) -> StatusCode {
    let body = serde_json::to_vec(&json!({
        "event": "participant_left",
        "id": event_id,
        "room": { "name": room },
        "participant": { "identity": "alice@a.test/web" },
    }))
    .expect("webhook body");
    livekit_webhook_handler(
        Extension(Arc::clone(state)),
        signed_webhook_headers_for(
            match secret {
                A_SECRET => "hook-a.test",
                C_SECRET => "hook-c.test",
                _ => "API-shared",
            },
            secret.as_bytes(),
            &body,
        ),
        Bytes::from(body),
    )
    .await
    .into_response()
    .status()
}

async fn ledgered(state: &WebSocketState, tenant: &str, event_id: &str) -> bool {
    state
        .deps
        .app_state
        .tenant_runtime(&TenantId::parse(tenant).expect("tenant id"))
        .expect("tenant runtime")
        .webhook_deliveries()
        .status(&WebhookEventId::try_new(event_id).expect("event id"))
        .await
        .expect("ledger status")
        == Some(WebhookDeliveryObservation::Done)
}

#[tokio::test]
async fn a_dedicated_tenants_delivery_is_verified_with_its_own_secret_and_routed_to_it() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state().await;

    assert_eq!(
        deliver(&state, A_SECRET, "EV_a", "alice@a.test::call-1").await,
        StatusCode::OK
    );
    assert!(ledgered(&state, "a.test", "EV_a").await);
    assert!(!ledgered(&state, "b.test", "EV_a").await);
}

#[tokio::test]
async fn the_shared_secret_cannot_sign_a_dedicated_tenants_rooms_and_the_reverse() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state().await;

    // The shared key against a dedicated tenant's room, 1:1 and MUC.
    for room in ["alice@a.test::call-1", "room@muc.a.test"] {
        assert_eq!(
            deliver(&state, SHARED_SECRET, "EV_shared_on_a", room).await,
            StatusCode::UNAUTHORIZED,
            "{room}"
        );
    }
    assert!(!ledgered(&state, "a.test", "EV_shared_on_a").await);

    // A dedicated key against a shared tenant's room.
    assert_eq!(
        deliver(&state, A_SECRET, "EV_a_on_b", "bob@b.test::call-1").await,
        StatusCode::UNAUTHORIZED
    );
    assert!(!ledgered(&state, "b.test", "EV_a_on_b").await);

    // The shared tenant's own key still works.
    assert_eq!(
        deliver(&state, SHARED_SECRET, "EV_b", "bob@b.test::call-1").await,
        StatusCode::OK
    );
    assert!(ledgered(&state, "b.test", "EV_b").await);
}

#[tokio::test]
async fn one_dedicated_tenants_key_cannot_sign_another_tenants_rooms() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state().await;

    // A valid signature from A gives it no authority over C.
    assert_eq!(
        deliver(&state, A_SECRET, "EV_a_on_c", "carol@c.test::call-1").await,
        StatusCode::UNAUTHORIZED
    );
    assert!(!ledgered(&state, "c.test", "EV_a_on_c").await);
    assert!(!ledgered(&state, "a.test", "EV_a_on_c").await);

    assert_eq!(
        deliver(&state, C_SECRET, "EV_c", "carol@c.test::call-1").await,
        StatusCode::OK
    );
    assert!(ledgered(&state, "c.test", "EV_c").await);
}

#[tokio::test]
async fn a_dedicated_key_cannot_sign_a_room_of_no_served_tenant() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state().await;

    // Reject a dedicated issuer before consulting an unrelated tenant.
    assert_eq!(
        deliver(
            &state,
            A_SECRET,
            "EV_a_on_unknown",
            "x@unknown.test::call-1"
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_signed_recording_uses_its_egress_room_and_a_roomless_event_uses_no_ledger() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state().await;
    let deliver_body = |issuer: &str, secret: &str, event| {
        let body = serde_json::to_vec(&event).expect("webhook");
        livekit_webhook_handler(
            Extension(Arc::clone(&state)),
            signed_webhook_headers_for(issuer, secret.as_bytes(), &body),
            Bytes::from(body),
        )
    };
    let event = json!({
        "event":"egress_ended", "id":"EV_recorded",
        "egressInfo":{"roomName":"meeting@muc.a.test"},
    });
    for (issuer, secret) in [
        ("API-a.test", A_SECRET),
        ("unknown", A_SECRET),
        ("hook-c.test", A_SECRET),
    ] {
        let result = deliver_body(issuer, secret, event.clone()).await;
        assert_eq!(result.into_response().status(), StatusCode::UNAUTHORIZED);
        assert!(!ledgered(&state, "a.test", "EV_recorded").await);
    }
    assert_eq!(
        deliver_body("hook-a.test", A_SECRET, event)
            .await
            .into_response()
            .status(),
        StatusCode::OK
    );
    assert!(ledgered(&state, "a.test", "EV_recorded").await);
    let empty = json!({"event":"room_finished","id":"EV_roomless"});
    assert_eq!(
        deliver_body("API-shared", SHARED_SECRET, empty)
            .await
            .into_response()
            .status(),
        StatusCode::OK
    );
    for tenant in ["localhost", "a.test", "b.test", "c.test"] {
        assert!(!ledgered(&state, tenant, "EV_roomless").await);
    }
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.webhook.events",
            &[("sfu", "unknown"), ("outcome", "unknown_key")]
        ),
        Some(2)
    );
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.webhook.events",
            &[("sfu", "shared"), ("outcome", "no_room")]
        ),
        Some(1)
    );
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.webhook.events",
            &[
                ("sfu", "dedicated"),
                ("tenant", "a.test"),
                ("outcome", "received")
            ]
        ),
        Some(1)
    );
}
