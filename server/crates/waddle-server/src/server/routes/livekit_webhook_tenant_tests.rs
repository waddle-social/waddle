//! Tenant routing and per-tenant dedupe of LiveKit webhook deliveries.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;
use waddle_broker_core::identity::TenantId;

use super::tests::signed_webhook_headers;
use super::{livekit_webhook_handler, WebSocketState};
use crate::server::routes::webhook_delivery::{WebhookDeliveryObservation, WebhookEventId};
use crate::server::routes::websocket::test_state::{
    create_test_websocket_state_with_ingress_factory, empty_extension_manager, TestStateOverrides,
};
use crate::server::routes::websocket::tests::RecordingSfu;
use crate::server::tenancy_bootstrap::TenantManifestSpec;
use crate::server::tenant_services::TenantServicesFactory;
use crate::server::topology::tenant_tests::multi_tenant_state;

fn id(raw: &str) -> TenantId {
    TenantId::parse(raw).expect("tenant id")
}

fn manifest(tenant_id: &str) -> TenantManifestSpec {
    serde_json::from_value(json!({ "tenantId": tenant_id, "admins": [], "hostnames": [tenant_id] }))
        .expect("manifest")
}

/// A deployment serving `tenant-a.test` and `tenant-b.test` beside its default
/// tenant. With `own_databases`, each of the two has its own Turso file;
/// otherwise they share the deployment's database.
async fn state(
    own_databases: bool,
    recorder: Arc<RecordingSfu>,
) -> (Arc<WebSocketState>, tempfile::TempDir) {
    let app_state = multi_tenant_state(
        &[manifest("tenant-a.test"), manifest("tenant-b.test")],
        Vec::new(),
    )
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    if own_databases {
        let factory = TenantServicesFactory::new(dir.path());
        for tenant in ["tenant-a.test", "tenant-b.test"] {
            app_state
                .open_tenant_services(&factory, &id(tenant))
                .await
                .expect("open tenant services");
        }
    }
    let state = create_test_websocket_state_with_ingress_factory(
        empty_extension_manager().await,
        TestStateOverrides {
            db_pool: Some(Arc::clone(&app_state.db_pool)),
            app_state: Some(app_state),
            call_sfu: Some(recorder),
            ..TestStateOverrides::default()
        },
        || std::future::ready(None),
    )
    .await;
    (state, dir)
}

async fn deliver(
    state: &Arc<WebSocketState>,
    event_id: &str,
    room: &str,
    identity: &str,
) -> StatusCode {
    let body = serde_json::to_vec(&json!({
        "event": "participant_left",
        "id": event_id,
        "room": { "name": room },
        "participant": { "identity": identity },
    }))
    .expect("webhook body");
    let secret = state
        .deps
        .protocol
        .sfu
        .as_ref()
        .expect("SFU")
        .webhook_secret_for_room(None)
        .expect("fixture webhook secret")
        .as_bytes()
        .to_vec();
    livekit_webhook_handler(
        Extension(Arc::clone(state)),
        signed_webhook_headers(&secret, &body),
        Bytes::from(body),
    )
    .await
    .into_response()
    .status()
}

async fn ledger_status(
    state: &WebSocketState,
    tenant: &str,
    event_id: &str,
) -> Option<WebhookDeliveryObservation> {
    state
        .deps
        .app_state
        .tenant_runtime(&id(tenant))
        .expect("tenant runtime")
        .webhook_deliveries()
        .status(&WebhookEventId::try_new(event_id).expect("event id"))
        .await
        .expect("ledger status")
}

#[tokio::test]
async fn one_event_id_is_processed_once_per_tenant() {
    // Hold the metrics lock: deliveries bump process-wide counters other tests read.
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    for own_databases in [false, true] {
        let recorder = Arc::new(RecordingSfu::default());
        let (state, _dir) = state(own_databases, recorder.clone()).await;

        for (room, identity) in [
            ("alice@tenant-a.test::call-1", "alice@tenant-a.test/web"),
            ("bob@tenant-b.test::call-1", "bob@tenant-b.test/web"),
        ] {
            assert_eq!(
                deliver(&state, "EV_same_everywhere", room, identity).await,
                StatusCode::OK
            );
        }
        assert_eq!(
            recorder.note_snapshot().len(),
            2,
            "own_databases={own_databases}: neither tenant's delivery is a duplicate of the other's"
        );
        for tenant in ["tenant-a.test", "tenant-b.test"] {
            assert_eq!(
                ledger_status(&state, tenant, "EV_same_everywhere").await,
                Some(WebhookDeliveryObservation::Done),
                "own_databases={own_databases} {tenant}"
            );
        }
    }
}

#[tokio::test]
async fn a_duplicate_within_a_tenant_is_still_dropped() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let recorder = Arc::new(RecordingSfu::default());
    let (state, _dir) = state(true, recorder.clone()).await;

    for _ in 0..2 {
        assert_eq!(
            deliver(
                &state,
                "EV_dup",
                "alice@tenant-a.test::call-1",
                "alice@tenant-a.test/web"
            )
            .await,
            StatusCode::OK
        );
    }
    assert_eq!(recorder.note_snapshot().len(), 1);
    assert_eq!(
        metrics.counter_sum("waddle.call.webhook.events", &[("outcome", "duplicate")]),
        Some(1)
    );
}

#[tokio::test]
async fn a_muc_room_is_ledgered_in_the_tenant_that_runs_its_service() {
    // Hold the metrics lock: deliveries bump process-wide counters other tests read.
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let recorder = Arc::new(RecordingSfu::default());
    let (state, _dir) = state(true, recorder).await;

    assert_eq!(
        deliver(
            &state,
            "EV_muc",
            "room@muc.tenant-b.test",
            "alice@tenant-b.test/web"
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        ledger_status(&state, "tenant-b.test", "EV_muc").await,
        Some(WebhookDeliveryObservation::Done)
    );
    assert_eq!(ledger_status(&state, "tenant-a.test", "EV_muc").await, None);
}

#[tokio::test]
async fn an_unknown_tenant_is_acknowledged_and_not_processed() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let recorder = Arc::new(RecordingSfu::default());
    let (state, _dir) = state(true, recorder.clone()).await;

    for (event_id, room, identity) in [
        (
            "EV_stranger_1to1",
            "eve@stranger.test::call-1",
            "eve@stranger.test/web",
        ),
        (
            "EV_stranger_muc",
            "room@muc.stranger.test",
            "eve@stranger.test/web",
        ),
    ] {
        assert_eq!(
            deliver(&state, event_id, room, identity).await,
            StatusCode::OK,
            "{event_id}: a permanent condition is acknowledged so LiveKit stops retrying"
        );
        for tenant in ["localhost", "tenant-a.test", "tenant-b.test"] {
            assert_eq!(ledger_status(&state, tenant, event_id).await, None);
        }
    }
    assert!(recorder.note_snapshot().is_empty());
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.webhook.events",
            &[("outcome", "unknown_tenant")]
        ),
        Some(2)
    );
}

#[tokio::test]
async fn webhook_events_are_counted_under_the_bounded_tenant_label() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let (state, _dir) = state(true, Arc::new(RecordingSfu::default())).await;

    for (event_id, room, identity) in [
        (
            "EV_m_a",
            "alice@tenant-a.test::c1",
            "alice@tenant-a.test/web",
        ),
        (
            "EV_m_a2",
            "alice@tenant-a.test::c2",
            "alice@tenant-a.test/web",
        ),
        ("EV_m_b", "room@muc.tenant-b.test", "bob@tenant-b.test/web"),
        ("EV_m_x", "eve@stranger.test::c1", "eve@stranger.test/web"),
    ] {
        assert_eq!(
            deliver(&state, event_id, room, identity).await,
            StatusCode::OK
        );
    }

    let received = |tenant: &str| {
        metrics
            .counter_sum(
                "waddle.call.webhook.events",
                &[("outcome", "received"), ("tenant", tenant)],
            )
            .unwrap_or(0)
    };
    assert_eq!(received("tenant-a.test"), 2);
    assert_eq!(received("tenant-b.test"), 1);
    assert_eq!(
        metrics.counter_sum(
            "waddle.call.webhook.events",
            &[("outcome", "unknown_tenant"), ("tenant", "unknown")]
        ),
        Some(1),
        "a delivery no served tenant owns is the unknown tenant, not its domain"
    );

    // Every tenant label value is a served tenant id or `unknown`: no JID, room
    // name, call id or event id reaches an attribute.
    let samples = metrics
        .counter_samples("waddle.call.webhook.events")
        .expect("webhook counter exported");
    assert!(!samples.is_empty());
    for (_, attributes) in samples {
        for (key, value) in attributes {
            if key == "tenant" {
                assert!(
                    ["localhost", "tenant-a.test", "tenant-b.test", "unknown"]
                        .contains(&value.as_str()),
                    "unexpected tenant label {value}"
                );
            }
            assert!(
                !value.contains('@') && !value.contains("EV_") && !value.contains("::"),
                "{key}={value} leaks an identifier"
            );
        }
    }
}
