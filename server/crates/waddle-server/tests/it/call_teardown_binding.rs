//! Persistence of exact call-incarnation and admission fences on delayed media work.

use waddle_server::call_teardown_outbox::{
    CallTeardownIntent, CallTeardownOutboxStore, TeardownTarget,
};
use waddle_server::db::Database;
use waddle_sfu::{CallBindingId, CallId, RoomSid, UnboundOccupantPolicy};

#[tokio::test]
async fn durable_room_sweep_deduplication_preserves_binding_and_admission_fences() {
    let db = Database::in_memory("durable-call-teardown-binding")
        .await
        .expect("database");
    let store = CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("store");
    let room_jid: jid::BareJid = "room@muc.example.test".parse().expect("room");
    let original = CallTeardownIntent {
        call_id: CallId::try_new(room_jid.to_string()).expect("call"),
        binding_id: Some(CallBindingId::from_uuid(uuid::Uuid::new_v4())),
        target: TeardownTarget::MujiRoomSweep {
            room_jid: room_jid.clone(),
            expected_admission_ms: Some(100),
        },
        generation: None,
        occupant: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        room_sid: Some(RoomSid::try_new("RM_original").expect("room SID")),
        session: None,
    };
    let original_id = store.enqueue(original.clone()).await.expect("enqueue");
    assert_eq!(
        store.enqueue(original.clone()).await.expect("dedupe"),
        original_id
    );
    let refreshed = CallTeardownIntent {
        target: TeardownTarget::MujiRoomSweep {
            room_jid,
            expected_admission_ms: Some(200),
        },
        ..original.clone()
    };
    let refreshed_id = store.enqueue(refreshed.clone()).await.expect("refresh");
    let successor = CallTeardownIntent {
        binding_id: Some(CallBindingId::from_uuid(uuid::Uuid::new_v4())),
        ..original.clone()
    };
    let successor_id = store.enqueue(successor.clone()).await.expect("successor");
    assert_ne!(original_id, refreshed_id);
    assert_ne!(original_id, successor_id);

    // A terminal binding may have advertised Muji before any provider room
    // was observed. Its binding/admission fences are sufficient for an
    // actor-only sweep, but an unbound legacy sweep still needs a room SID.
    let never_observed = CallTeardownIntent {
        room_sid: None,
        ..successor.clone()
    };
    let never_observed_id = store
        .enqueue(never_observed.clone())
        .await
        .expect("unobserved terminal sweep");
    assert_eq!(
        store
            .enqueue(never_observed.clone())
            .await
            .expect("nullable SID dedupe"),
        never_observed_id
    );
    assert!(store
        .enqueue(CallTeardownIntent {
            binding_id: None,
            ..never_observed.clone()
        })
        .await
        .is_err());

    // Reopening the outbox must restore the same typed fences, not derive
    // them from a call name or current provider.
    drop(store);
    let reopened = CallTeardownOutboxStore::try_new(db).await.expect("reopen");
    for (id, expected) in [
        (original_id, original),
        (refreshed_id, refreshed),
        (successor_id, successor),
        (never_observed_id, never_observed),
    ] {
        let job = reopened
            .find(&id)
            .await
            .expect("lookup")
            .expect("queued row");
        assert_eq!(job.intent, expected);
    }
}

#[cfg(feature = "test-support")]
mod webhook {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    use waddle_server::call_binding::{CallBindingStore, ProviderDescriptor};
    use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
    use waddle_server::test_support::{
        livekit_webhook_router, websocket_state_with_durable_calls, WebSocketState,
    };
    use waddle_sfu::{
        ApiKey, ApiSecret, CallId, Identity, ListedRoom, LiveKitAdmin, LiveKitSfu,
        MediaCapabilities, RoomOccupancy, SfuConfig, SfuError, TenantSfu, TurnHost,
        TurnSharedSecret, WebsocketUrl,
    };

    const KEY: &str = "test-binding-provider-key";
    const SECRET: &str = "test-binding-provider-secret-at-least-32-bytes";

    type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

    struct EmptyAdmin;

    impl LiveKitAdmin for EmptyAdmin {
        fn list_rooms(&self) -> AdminFuture<'_, Vec<ListedRoom>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn remove_participant<'a>(&'a self, _: &'a CallId, _: &'a Identity) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn delete_room<'a>(&'a self, _: &'a CallId) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn update_participant<'a>(
            &'a self,
            _: &'a CallId,
            _: &'a Identity,
            _: MediaCapabilities,
        ) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn room_occupancy<'a>(&'a self, _: &'a CallId) -> AdminFuture<'a, RoomOccupancy> {
            Box::pin(async {
                Ok(RoomOccupancy {
                    waddle: Vec::new(),
                    foreign: 0,
                })
            })
        }
    }

    async fn deliver(state: &Arc<WebSocketState>, event: serde_json::Value) -> StatusCode {
        let body = event.to_string();
        let claims = serde_json::json!({
            "sha256": STANDARD.encode(Sha256::digest(body.as_bytes())),
            "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
            "iat": chrono::Utc::now().timestamp(),
            "iss": KEY,
        });
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .expect("sign fixture event");
        livekit_webhook_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/livekit/webhook")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("webhook response")
            .status()
    }

    #[tokio::test]
    async fn room_finish_requires_the_current_durable_observed_incarnation() {
        let config = SfuConfig {
            api_key: ApiKey::new(KEY),
            api_secret: ApiSecret::from_text(SECRET).expect("secret"),
            webhook_secret: ApiSecret::from_text(SECRET).expect("secret"),
            ws_url: WebsocketUrl::try_new("wss://binding.test/".parse().expect("URL"))
                .expect("endpoint"),
            turn_host: TurnHost::new("turn.example.test"),
            turn_tls_port: 443,
            turn_udp_port: 3478,
            turn_shared_secret: TurnSharedSecret::from_text("test-only-turn"),
            token_ttl: chrono::Duration::seconds(60),
            turn_ttl: chrono::Duration::seconds(60),
        };
        let descriptor =
            ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
        let provider = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
            config,
            Arc::new(EmptyAdmin),
        ))));
        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId": "example.com", "admins": [], "hostnames": ["example.com"], "calls": {"enabled": true}
        })).expect("manifest");
        let (state, database, manager) =
            websocket_state_with_durable_calls(descriptor, provider, &manifest, None).await;
        let store = CallBindingStore::new(database);
        let call = CallId::try_new("alice@example.com::webhook-fence").expect("call");
        let first = manager.admit(&call, true).await.expect("admit");
        let join = |event_id: &str, binding: waddle_sfu::CallBindingId, sid: &str| {
            serde_json::json!({
                "event": "participant_joined", "id": event_id,
                "room": {"name": call.as_str(), "sid": sid},
                "participant": {"identity":"alice@example.com/device", "sid":"PA_fixture",
                    "attributes":{"waddle.call_binding_id": binding.as_uuid().to_string()}}
            })
        };
        let finish = |event_id: &str, sid: &str| {
            serde_json::json!({
                "event":"room_finished", "id":event_id, "room":{"name":call.as_str(),"sid":sid}
            })
        };
        // Room-name events alone cannot establish durable incarnation proof.
        assert_eq!(
            deliver(&state, finish("EV_before_join", "RM_first")).await,
            StatusCode::OK
        );
        assert_eq!(
            store
                .active_binding(&call)
                .await
                .expect("read")
                .expect("live")
                .id,
            first.id
        );
        assert_eq!(
            deliver(&state, join("EV_first_join", first.id, "RM_first")).await,
            StatusCode::OK
        );
        assert_eq!(
            store
                .active_binding(&call)
                .await
                .expect("read")
                .expect("observed")
                .observed_room_sid
                .expect("SID")
                .as_str(),
            "RM_first"
        );
        assert_eq!(
            deliver(&state, finish("EV_first_finish", "RM_first")).await,
            StatusCode::OK
        );
        assert!(store.active_binding(&call).await.expect("read").is_none());

        // Reuse the same physical SFU and name. A delayed delivery from the
        // old token receipt cannot establish the successor's SID or end it.
        let successor = manager.admit(&call, true).await.expect("re-admit");
        assert_ne!(first.id, successor.id);
        assert_eq!(
            deliver(&state, join("EV_late_join", first.id, "RM_first")).await,
            StatusCode::OK
        );
        assert_eq!(
            deliver(&state, finish("EV_late_finish", "RM_first")).await,
            StatusCode::OK
        );
        let current = store
            .active_binding(&call)
            .await
            .expect("read")
            .expect("successor");
        assert_eq!(current.id, successor.id);
        assert!(current.observed_room_sid.is_none());
    }
}
