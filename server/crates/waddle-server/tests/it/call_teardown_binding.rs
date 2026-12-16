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
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    use waddle_server::call_binding::{
        BindingEndReason, CallBinding, CallBindingStore, ProviderDescriptor,
    };
    use waddle_server::call_binding_runtime::CallBindingManager;
    use waddle_server::db::Database;
    use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
    use waddle_server::test_support::{
        call_teardown_failure_sink, drain_bound_call_teardown_at, livekit_webhook_router,
        publish_authorized_call_participant, websocket_state_with_durable_calls,
        websocket_state_with_durable_calls_on_database, WebSocketState,
    };
    use waddle_sfu::{
        AdminCallSite, ApiKey, ApiSecret, CallId, CallTeardownIntentLite, Identity, JoinToken,
        JtiHash, ListedRoom, ListedRoomName, LiveKitAdmin, LiveKitSfu, LiveParticipant,
        MediaCapabilities, MintGrant, ParticipantSid, RoomOccupancy, RoomSid, SfuConfig, SfuError,
        SfuService, TeardownTargetLite, TenantSfu, TurnHost, TurnSharedSecret,
        UnboundOccupantPolicy, WebsocketUrl,
    };
    use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
    use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
    use waddle_xmpp::telemetry::test_support;
    use waddle_xmpp_core::OccupancySessionGeneration;

    const KEY: &str = "test-binding-provider-key";
    const SECRET: &str = "test-binding-provider-secret-at-least-32-bytes";

    type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

    struct EmptyAdmin;

    impl LiveKitAdmin for EmptyAdmin {
        fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        accept_admin_mutations!();

        fn room_publications<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
        ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
            panic!("unexpected call publication listing")
        }

        fn mute_published_track<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
            _: &'a waddle_sfu::Identity,
            _: &'a waddle_sfu::TrackSid,
        ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
            panic!("unexpected track mute")
        }

        fn room_occupancy<'a>(
            &'a self,
            _site: AdminCallSite,
            _: &'a CallId,
        ) -> AdminFuture<'a, RoomOccupancy> {
            Box::pin(async {
                Ok(RoomOccupancy {
                    waddle: Vec::new(),
                    foreign: 0,
                })
            })
        }
    }

    async fn deliver(state: &Arc<WebSocketState>, event: serde_json::Value) -> StatusCode {
        deliver_signed(state, event, SECRET).await
    }

    async fn deliver_signed(
        state: &Arc<WebSocketState>,
        event: serde_json::Value,
        secret: &str,
    ) -> StatusCode {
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
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("sign fixture event");
        deliver_raw(state, body, Some(&format!("Bearer {token}"))).await
    }

    async fn deliver_raw(
        state: &Arc<WebSocketState>,
        body: String,
        auth: Option<&str>,
    ) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/v1/livekit/webhook");
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        livekit_webhook_router(state.clone())
            .oneshot(request.body(Body::from(body)).expect("request"))
            .await
            .expect("webhook response")
            .status()
    }

    const REVOCATION_ROOM_SID: &str = "RM_revoked";

    #[derive(Default)]
    struct RevocationAdmin {
        occupancy: Mutex<Option<(CallId, LiveParticipant)>>,
        removals: Mutex<Vec<(AdminCallSite, CallId, Identity)>>,
    }

    impl RevocationAdmin {
        fn observe(&self, binding: &CallBinding, token: &JoinToken, sid: &str) {
            *self.occupancy.lock().expect("occupancy") = Some((
                binding.call_id.clone(),
                LiveParticipant {
                    jti_hash: Some(JtiHash::of(&token.jti)),
                    identity: token.identity.clone(),
                    participant_sid: Some(ParticipantSid::try_new(sid).expect("participant SID")),
                    media_generation: None,
                    binding_id: Some(binding.id),
                    media_access: None,
                },
            ));
        }

        fn listed_room(call: &CallId) -> ListedRoom {
            ListedRoom {
                name: ListedRoomName::Waddle(call.clone()),
                sid: Some(RoomSid::try_new(REVOCATION_ROOM_SID).expect("room SID")),
                num_participants: Some(1),
            }
        }

        fn take_removals(&self) -> Vec<(AdminCallSite, CallId, Identity)> {
            std::mem::take(&mut *self.removals.lock().expect("removals"))
        }
    }

    impl LiveKitAdmin for RevocationAdmin {
        fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
            Box::pin(async {
                Ok(self
                    .occupancy
                    .lock()
                    .expect("occupancy")
                    .iter()
                    .map(|(call, _)| Self::listed_room(call))
                    .collect())
            })
        }

        fn lookup_room<'a>(
            &'a self,
            _: AdminCallSite,
            call: &'a CallId,
        ) -> AdminFuture<'a, Option<ListedRoom>> {
            Box::pin(async move {
                Ok(self
                    .occupancy
                    .lock()
                    .expect("occupancy")
                    .as_ref()
                    .filter(|(current, _)| current == call)
                    .map(|(current, _)| Self::listed_room(current)))
            })
        }

        fn room_publications<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
        ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
            panic!("unexpected publication listing")
        }

        fn mute_published_track<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
            _: &'a waddle_sfu::Identity,
            _: &'a waddle_sfu::TrackSid,
        ) -> AdminFuture<'a, waddle_sfu::TrackMuteOutcome> {
            panic!("unexpected track mute")
        }

        fn room_occupancy<'a>(
            &'a self,
            _site: AdminCallSite,
            call: &'a CallId,
        ) -> AdminFuture<'a, RoomOccupancy> {
            Box::pin(async move {
                Ok(RoomOccupancy {
                    waddle: self
                        .occupancy
                        .lock()
                        .expect("occupancy")
                        .iter()
                        .filter(|(current, _)| current == call)
                        .map(|(_, participant)| participant.clone())
                        .collect(),
                    foreign: 0,
                })
            })
        }

        fn remove_participant<'a>(
            &'a self,
            site: AdminCallSite,
            call: &'a CallId,
            identity: &'a waddle_sfu::Identity,
        ) -> AdminFuture<'a, ()> {
            Box::pin(async move {
                self.removals.lock().expect("removals").push((
                    site,
                    call.clone(),
                    identity.clone(),
                ));
                let mut occupancy = self.occupancy.lock().expect("occupancy");
                if occupancy.as_ref().is_some_and(|(current, participant)| {
                    current == call && &participant.identity == identity
                }) {
                    *occupancy = None;
                }
                Ok(())
            })
        }

        fn delete_room<'a>(&'a self, _: AdminCallSite, _: &'a CallId) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn update_participant<'a>(
            &'a self,
            _: AdminCallSite,
            _: &'a CallId,
            _: &'a waddle_sfu::Identity,
            _: waddle_sfu::MediaCapabilities,
        ) -> AdminFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    struct RevocationFixture(tempfile::TempDir);

    impl RevocationFixture {
        async fn new() -> Self {
            let directory = tempfile::tempdir().expect("tenant directory");
            build_template(
                &directory.path().join("tenant.db"),
                TENANT_BASELINE_SQL,
                TENANT_SCHEMA_VERSION,
            )
            .await
            .expect("tenant baseline");
            Self(directory)
        }

        async fn start(
            &self,
            admin: Arc<RevocationAdmin>,
        ) -> (Arc<WebSocketState>, Database, Arc<CallBindingManager>) {
            self.start_with_outbox(admin, None).await
        }

        async fn start_with_outbox(
            &self,
            admin: Arc<RevocationAdmin>,
            outbox: Option<waddle_sfu::TeardownOutbox>,
        ) -> (Arc<WebSocketState>, Database, Arc<CallBindingManager>) {
            let config = SfuConfig {
                api_key: ApiKey::new(KEY),
                api_secret: ApiSecret::from_text(SECRET).expect("secret"),
                webhook_api_key: None,
                webhook_secret: ApiSecret::from_text(SECRET).expect("secret"),
                ws_url: WebsocketUrl::try_new("wss://binding.test/".parse().expect("URL"))
                    .expect("endpoint"),
                turn_host: TurnHost::new("turn.example.test"),
                turn_tls_port: 443,
                turn_udp_port: 3478,
                turn_shared_secret: TurnSharedSecret::from_text("test-only-turn"),
                token_ttl: chrono::Duration::seconds(600),
                turn_ttl: chrono::Duration::seconds(60),
            };
            let descriptor = ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key)
                .expect("descriptor");
            let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
                "tenantId": "example.com", "admins": [], "hostnames": ["example.com"], "calls": {"enabled": true}
            }))
            .expect("manifest");
            let options =
                TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
            let db = Database::from_tenant_db(
                "pending-revocation",
                TenantDb::open(&self.0.path().join("tenant.db"), options)
                    .await
                    .expect("tenant DB"),
            );
            let mut service = LiveKitSfu::with_admin(config, admin);
            if let Some(outbox) = outbox {
                service = service.with_teardown_outbox(outbox);
            }
            websocket_state_with_durable_calls_on_database(
                descriptor,
                Arc::new(TenantSfu::new(Arc::new(service))),
                &manifest,
                None,
                db,
                Duration::from_secs(60),
            )
            .await
        }
    }

    #[derive(Clone, Copy)]
    enum Refresh {
        None,
        BeforeInsert,
        AfterInsert,
        NoPublication,
        NewSession,
    }

    // Only the interleaving and provider transport are controlled. Both
    // publications, SQL inserts and provider drain use the tenant authority.
    async fn durable_hangup(refresh: Refresh) {
        use std::sync::OnceLock;
        use tokio::sync::Notify;
        use waddle_server::test_support::{
            call_teardown_outbox, publish_authorized_call_participant_with,
        };
        use waddle_sfu::{
            CallState, ObservedCallSids, SessionBinding, SessionPublication, SfuReconciler,
            TeardownDisposition, TeardownOutbox, TeardownResolution,
        };

        let fixture = RevocationFixture::new().await;
        let admin = Arc::new(RevocationAdmin::default());
        let bound = Arc::new(OnceLock::<TeardownOutbox>::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let slot = Arc::clone(&bound);
        let single = Arc::clone(&bound);
        let barrier = (Arc::clone(&entered), Arc::clone(&release));
        let writer = TeardownOutbox {
            track: Arc::new(|| Box::new(())),
            report: Arc::new(move |intent| (single.get().expect("outbox").report)(intent)),
            persist: Arc::new(move |intents, request| {
                let commit = (slot.get().expect("outbox").persist)(intents, request);
                let (entered, release) = barrier.clone();
                Box::pin(async move {
                    if matches!(refresh, Refresh::AfterInsert | Refresh::NoPublication) {
                        let result = commit.await;
                        entered.notify_one();
                        release.notified().await;
                        result
                    } else {
                        entered.notify_one();
                        release.notified().await;
                        commit.await
                    }
                })
            }),
        };
        let (state, _db, manager) = fixture.start_with_outbox(admin.clone(), Some(writer)).await;
        assert!(bound.set(call_teardown_outbox(&state)).is_ok());
        let call = CallId::try_new("hangup@muc.example.com").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let occupant = OccupancySessionGeneration::mint();
        let router = manager.router();
        router
            .reconcile_active_calls(chrono::Duration::zero())
            .await;
        let publish = |sid: &'static str| {
            let room = call.clone();
            let who = identity.clone();
            publish_authorized_call_participant_with(
                &state,
                &call,
                &identity,
                occupant,
                move |sfu| {
                    let expected = sfu
                        .participant_registration_expectation(&room, &who)
                        .expect("registration");
                    sfu.issue_join_token_with_session(
                        &MintGrant::unchecked(&room, &who),
                        MediaCapabilities::direct_call_peer(),
                        SessionPublication {
                            session: &SessionBinding::try_new(sid).expect("sid"),
                            occupant,
                            expected,
                        },
                    )
                    .expect("mint")
                    .expect("publish")
                },
            )
        };
        let (binding, initial) = publish("session").await;
        let sids = ObservedCallSids {
            binding_id: Some(binding.id),
            room_sid: Some(RoomSid::try_new(REVOCATION_ROOM_SID).expect("room SID")),
            participant_sid: Some(ParticipantSid::try_new("PA_same").expect("participant SID")),
            media_generation: Some(occupant),
            observed_event_at: None,
        };
        admin.observe(&binding, &initial, "PA_same");
        router.register_call_participant_observed(&call, &identity, &sids);
        let store = manager.binding_outbox(&call).expect("owning outbox");
        let TeardownDisposition::Pending(receipt) =
            router.unregister_call_participant(&call, &identity, None)
        else {
            panic!("must wait for the tenant writer");
        };
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("writer entered");
        assert!(router.has_call_participant(&call, &identity));
        assert!(admin.take_removals().is_empty());
        if matches!(refresh, Refresh::AfterInsert | Refresh::NoPublication) {
            assert_eq!(store.queue_stats().await.expect("stats").queued_count, 2);
        }
        if matches!(refresh, Refresh::NoPublication) {
            // An admission callback can return an error stanza without
            // actually issuing credentials. It must leave the hangup intact.
            publish_authorized_call_participant(&state, &call, &identity, occupant).await;
        }
        let refreshed = if matches!(refresh, Refresh::None | Refresh::NoPublication) {
            None
        } else {
            let sid = if matches!(refresh, Refresh::NewSession) {
                "new"
            } else {
                "session"
            };
            let (current, token) = publish(sid).await;
            assert_eq!(current.id, binding.id);
            admin.observe(&current, &token, "PA_same");
            Some(token)
        };
        release.notify_one();
        let outcome = tokio::time::timeout(Duration::from_secs(10), receipt.wait())
            .await
            .expect("commit");
        if refreshed.is_some() {
            assert_eq!(outcome, TeardownResolution::Superseded);
            // Before insertion no work survives. After insertion only the
            // independent, empty-room-guarded cleanup remains.
            let expected = if matches!(refresh, Refresh::AfterInsert) {
                1
            } else {
                0
            };
            assert_eq!(
                store
                    .queue_stats()
                    .await
                    .expect("superseded queue")
                    .queued_count,
                expected
            );
        } else {
            assert_eq!(outcome, TeardownResolution::Applied(CallState::Ended));
            assert_eq!(
                store
                    .queue_stats()
                    .await
                    .expect("both effects durable")
                    .queued_count,
                2
            );
        }
        drain_bound_call_teardown_at(&state, &store, waddle_server::time::now_ms() + 1_000_000)
            .await
            .expect("drain");
        if let Some(token) = refreshed {
            assert!(router.has_call_participant(&call, &identity));
            assert!(!router.is_revoked(&token.jti));
            assert!(
                admin.take_removals().is_empty(),
                "stale hangup ejected refreshed media"
            );
        } else {
            assert!(!router.has_call_participant(&call, &identity));
            assert_eq!(
                admin.take_removals().len(),
                1,
                "provider path must actually run"
            );
        }
    }

    #[tokio::test]
    async fn durable_hangup_reaches_the_tenant_outbox_and_provider() {
        durable_hangup(Refresh::None).await;
    }

    #[tokio::test]
    async fn token_refresh_before_hangup_insert_preserves_the_same_session() {
        durable_hangup(Refresh::BeforeInsert).await;
    }

    #[tokio::test]
    async fn token_refresh_after_hangup_insert_preserves_the_same_session() {
        durable_hangup(Refresh::AfterInsert).await;
    }

    #[tokio::test]
    async fn admission_without_publication_keeps_the_hangup_durable() {
        durable_hangup(Refresh::NoPublication).await;
    }

    #[tokio::test]
    async fn new_session_before_hangup_insert_survives_the_durable_drain() {
        durable_hangup(Refresh::NewSession).await;
    }

    async fn revocation_count(database: &Database, binding: &CallBinding) -> i64 {
        let connection = database.guard().await.expect("tenant database");
        let mut rows = connection
            .query(
                "SELECT COUNT(*) FROM call_revoked_tokens WHERE binding_id=?",
                waddle_server::db_params![binding.id.to_string()],
            )
            .await
            .expect("count revoked tokens");
        rows.next()
            .await
            .expect("SQL row")
            .expect("count")
            .get(0)
            .expect("integer count")
    }

    fn mint(manager: &CallBindingManager, call: &CallId, identity: &Identity) -> JoinToken {
        manager
            .router()
            .issue_join_token(
                &MintGrant::unchecked(call, identity),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("join token")
    }

    fn join_event(binding: &CallBinding, token: &JoinToken, sid: &str) -> serde_json::Value {
        let claims = jsonwebtoken::decode::<serde_json::Value>(
            token.jwt.as_str(),
            &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
            &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
        )
        .expect("signed join token")
        .claims;
        assert_eq!(
            claims["attributes"]["waddle.jti_hash"],
            hex::encode(Sha256::digest(token.jti.as_str().as_bytes())),
        );
        serde_json::json!({
            "event": "participant_joined", "id": format!("EV_{sid}"),
            "room": {"name": binding.call_id.as_str(), "sid": REVOCATION_ROOM_SID},
            "participant": {
                "identity": token.identity.as_livekit_identity(),
                "sid": sid,
                "attributes": claims["attributes"],
            }
        })
    }

    async fn block_revocation_writes(database: &Database) {
        database
            .guard()
            .await
            .expect("database")
            .execute(
                "CREATE TRIGGER fail_revocation_insert BEFORE INSERT ON call_revoked_tokens \
             BEGIN SELECT RAISE(ABORT, 'test revocation writer outage'); END",
                (),
            )
            .await
            .expect("block revocation writes");
    }

    #[tokio::test]
    async fn delivered_join_ejects_pending_hashes_before_revocation_commit() {
        let fixture = RevocationFixture::new().await;
        let call = CallId::try_new("alice@example.com::pending-commit").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let admin = Arc::new(RevocationAdmin::default());
        let (state, database, manager) = fixture.start(Arc::clone(&admin)).await;
        let binding = manager.admit(&call, true).await.expect("admit");
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        let first = mint(&manager, &call, &identity);
        let second = mint(&manager, &call, &identity);
        block_revocation_writes(&database).await;
        for token in [&first, &second] {
            manager
                .router()
                .revoke_issued_token(&call, &identity, &token.jti);
        }
        let fresh = mint(&manager, &call, &identity);
        assert_eq!(revocation_count(&database, &binding).await, 0);

        for (token, sid) in [(&first, "PA_pending_one"), (&second, "PA_pending_two")] {
            admin.observe(&binding, token, sid);
            assert_eq!(
                deliver(&state, join_event(&binding, token, sid)).await,
                StatusCode::OK
            );
            drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
                .await
                .expect("drain uncommitted revocation");
            assert_eq!(
                admin.take_removals(),
                vec![(
                    AdminCallSite::AuthorizationRevoked,
                    call.clone(),
                    identity.clone()
                )]
            );
        }
        admin.observe(&binding, &fresh, "PA_pending_fresh");
        assert_eq!(
            deliver(&state, join_event(&binding, &fresh, "PA_pending_fresh")).await,
            StatusCode::OK
        );
        drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
            .await
            .expect("drain fresh join");
        assert!(admin.take_removals().is_empty());
        assert_eq!(revocation_count(&database, &binding).await, 0);
    }

    #[tokio::test]
    async fn departure_webhook_retries_when_revocation_cannot_commit() {
        let fixture = RevocationFixture::new().await;
        let call = CallId::try_new("alice@example.com::revocation-retry").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let (state, database, manager) = fixture.start(Arc::new(RevocationAdmin::default())).await;
        let binding = manager.admit(&call, true).await.expect("admit");
        let token = mint(&manager, &call, &identity);
        let mut left = join_event(&binding, &token, "PA_departing");
        assert_eq!(deliver(&state, left.clone()).await, StatusCode::OK);
        left["event"] = serde_json::json!("participant_left");
        left["id"] = serde_json::json!("EV_revocation_left");
        block_revocation_writes(&database).await;

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(4), deliver(&state, left.clone()))
                .await
                .expect("webhook returns within its commit budget"),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(revocation_count(&database, &binding).await, 0);
        let _fresh = mint(&manager, &call, &identity);
        manager.router().register_call_participant(&call, &identity);

        database
            .guard()
            .await
            .expect("database")
            .execute("DROP TRIGGER fail_revocation_insert", ())
            .await
            .expect("restore revocation writer");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if deliver(&state, left.clone()).await == StatusCode::OK {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("redelivery succeeds after revocation commits");
        assert_eq!(revocation_count(&database, &binding).await, 1);
    }

    #[tokio::test]
    async fn departure_webhook_redelivery_restores_revocation_after_cold_restart() {
        let fixture = RevocationFixture::new().await;
        let call = CallId::try_new("alice@example.com::departure-restart").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let (state, database, manager) = fixture.start(Arc::new(RevocationAdmin::default())).await;
        let binding = manager.admit(&call, true).await.expect("admit");
        let token = mint(&manager, &call, &identity);
        let mut left = join_event(&binding, &token, "PA_departed_before_restart");
        assert_eq!(deliver(&state, left.clone()).await, StatusCode::OK);
        left["event"] = serde_json::json!("participant_left");
        left["id"] = serde_json::json!("EV_departed_before_restart");
        block_revocation_writes(&database).await;
        assert_eq!(
            deliver(&state, left.clone()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(revocation_count(&database, &binding).await, 0);
        drop(manager);
        drop(state);
        database.close().await.expect("close first database owner");

        let (state, database, _) = fixture.start(Arc::new(RevocationAdmin::default())).await;
        assert_eq!(
            deliver(&state, left.clone()).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "redelivery must wait for the departing credential to commit after restart"
        );
        assert_eq!(revocation_count(&database, &binding).await, 0);
        database
            .guard()
            .await
            .expect("database")
            .execute("DROP TRIGGER fail_revocation_insert", ())
            .await
            .expect("restore revocation writer");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if deliver(&state, left.clone()).await == StatusCode::OK {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("redelivery succeeds after revocation commits");

        let connection = database.guard().await.expect("tenant database");
        let mut rows = connection
            .query(
                "SELECT jti_hash FROM call_revoked_tokens WHERE binding_id=? AND identity=?",
                waddle_server::db_params![binding.id.to_string(), identity.as_livekit_identity()],
            )
            .await
            .expect("query revoked departure credential");
        let hash: String = rows
            .next()
            .await
            .expect("SQL row")
            .expect("revocation")
            .get(0)
            .expect("stored hash");
        assert_eq!(hash, JtiHash::of(&token.jti).as_str());
        assert!(rows.next().await.expect("SQL row").is_none());
    }

    #[tokio::test]
    async fn revocation_commits_while_teardown_persistence_retries() {
        let fixture = RevocationFixture::new().await;
        let call = CallId::try_new("alice@example.com::teardown-outage").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let (state, database, manager) = fixture.start(Arc::new(RevocationAdmin::default())).await;
        let binding = manager.admit(&call, true).await.expect("admit");
        let token = mint(&manager, &call, &identity);
        database
            .guard()
            .await
            .expect("database")
            .execute(
                "CREATE TRIGGER fail_teardown_insert BEFORE INSERT ON call_teardown_outbox
             BEGIN SELECT RAISE(ABORT, 'test teardown writer outage'); END",
                (),
            )
            .await
            .expect("block teardown inserts");
        let sink = call_teardown_failure_sink(&state);
        let receipt = sink(CallTeardownIntentLite {
            call_id: call.clone(),
            binding_id: Some(binding.id),
            target: TeardownTargetLite::Room,
            generation: None,
            room_sid: None,
            occupant_session: None,
            unbound_occupant: UnboundOccupantPolicy::Keep,
            session: None,
        });
        tokio::pin!(receipt);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut receipt)
                .await
                .is_err(),
            "unrelated teardown write is retrying"
        );

        manager
            .router()
            .revoke_issued_token(&call, &identity, &token.jti);
        assert!(
            manager
                .router()
                .wait_for_revocation_persistence(&call, &identity)
                .await,
            "revocation is independent of teardown retry"
        );
        assert_eq!(revocation_count(&database, &binding).await, 1);
    }

    #[tokio::test]
    async fn revoked_token_join_is_ejected_after_cold_restart() {
        let fixture = RevocationFixture::new().await;
        let call = CallId::try_new("alice@example.com::pending-revocation").expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let admin = Arc::new(RevocationAdmin::default());
        let (state, database, manager) = fixture.start(Arc::clone(&admin)).await;
        let binding = manager.admit(&call, true).await.expect("admit");
        let token = mint(&manager, &call, &identity);
        let live = mint(&manager, &call, &identity);
        manager.router().register_call_participant(&call, &identity);
        manager
            .router()
            .revoke_issued_token(&call, &identity, &token.jti);
        assert!(
            manager
                .router()
                .wait_for_revocation_persistence(&call, &identity)
                .await
        );
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
            .await
            .expect("drain before join");
        assert!(admin.removals.lock().expect("removals").is_empty());
        drop(outbox);
        drop(manager);
        drop(state);
        database.close().await.expect("close first database owner");

        let admin = Arc::new(RevocationAdmin::default());
        let (state, database, manager) = fixture.start(Arc::clone(&admin)).await;
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        assert_ne!(live.jti, token.jti);
        admin.observe(&binding, &live, "PA_fresh");
        assert_eq!(
            deliver(&state, join_event(&binding, &live, "PA_fresh")).await,
            StatusCode::OK
        );
        drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
            .await
            .expect("drain after fresh join");
        assert!(admin.take_removals().is_empty());

        admin.observe(&binding, &token, "PA_revoked");
        assert_eq!(
            deliver(&state, join_event(&binding, &token, "PA_revoked")).await,
            StatusCode::OK
        );
        admin.observe(&binding, &live, "PA_replacement");
        drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
            .await
            .expect("drain stale observed SID");
        assert!(admin.take_removals().is_empty());

        admin.observe(&binding, &token, "PA_revoked_again");
        assert_eq!(
            deliver(&state, join_event(&binding, &token, "PA_revoked_again")).await,
            StatusCode::OK
        );
        drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
            .await
            .expect("drain after revoked join");
        assert_eq!(
            admin.take_removals(),
            vec![(AdminCallSite::AuthorizationRevoked, call, identity)],
            "the bound SFU must eject the revoked credential after restart"
        );
        assert_eq!(revocation_count(&database, &binding).await, 1);
        assert!(manager
            .end_confirmed(&binding, BindingEndReason::Completed)
            .await
            .expect("end binding"));
        assert_eq!(revocation_count(&database, &binding).await, 0);
    }

    #[tokio::test]
    async fn revoked_departure_tokens_are_ejected_by_reconcile_after_cold_restart() {
        let fixture = RevocationFixture::new().await;
        let room: jid::BareJid = "pending-revocation@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.as_str()).expect("call");
        let identity = Identity::from_jid("alice@example.com/web".parse().expect("identity"));
        let (state, database, manager) = fixture.start(Arc::new(RevocationAdmin::default())).await;
        let binding = publish_authorized_call_participant(
            &state,
            &call,
            &identity,
            OccupancySessionGeneration::mint(),
        )
        .await;
        let first = mint(&manager, &call, &identity);
        let second = mint(&manager, &call, &identity);
        manager.router().register_call_participant(&call, &identity);
        // clear_local_state preserves credentials minted in the same clock tick.
        tokio::time::sleep(Duration::from_millis(1)).await;
        manager
            .router()
            .note_participant_left(&call, &identity, None);
        assert!(
            manager
                .router()
                .wait_for_revocation_persistence(&call, &identity)
                .await
        );
        drop(manager);
        drop(state);
        database.close().await.expect("close first database owner");

        let admin = Arc::new(RevocationAdmin::default());
        let (state, database, manager) = fixture.start(Arc::clone(&admin)).await;
        let (_, authority) = manager.authorities().await.pop().expect("owning authority");
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        let provider = manager
            .router()
            .bound_sfu(&call, binding.id)
            .expect("original SFU");
        // The room owner may be offline while LiveKit still accepts a
        // credential. An owed Muji clear must not defer its media eviction.
        outbox
            .enqueue(super::CallTeardownIntent {
                call_id: call.clone(),
                binding_id: Some(binding.id),
                target: super::TeardownTarget::MujiPresenceClear {
                    room_jid: room,
                    departed: identity.as_jid().clone(),
                    participant_sid: None,
                },
                generation: None,
                occupant: None,
                unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
                room_sid: None,
                session: None,
            })
            .await
            .expect("queue room-owner cleanup");
        assert_eq!(revocation_count(&database, &binding).await, 2);
        let fresh = mint(&manager, &call, &identity);
        admin.observe(&binding, &fresh, "PA_fresh");
        let now = waddle_server::time::now_ms();
        authority
            .reconcile_media_bindings(now)
            .await
            .expect("reconcile a fresh credential");
        drain_bound_call_teardown_at(&state, &outbox, now)
            .await
            .expect("drain after fresh credential");
        assert!(admin.take_removals().is_empty());

        for (token, sid) in [(&first, "PA_first"), (&second, "PA_second")] {
            let now = waddle_server::time::now_ms();
            admin.observe(&binding, token, sid);
            authority
                .reconcile_media_bindings(now)
                .await
                .expect("reconcile without webhook");
            // A later local restore normally supersedes work older than
            // the 2s clock margin. It cannot supersede this exact media SID.
            if sid == "PA_first" {
                tokio::time::sleep(Duration::from_millis(2100)).await;
            }
            provider
                .reconciler
                .reconcile_active_calls(chrono::Duration::zero())
                .await;
            if sid == "PA_first" {
                assert!(provider
                    .service
                    .participant_registered_at(&call, &identity)
                    .is_some_and(|registered| registered.timestamp_millis() > now + 2000));
            }
            drain_bound_call_teardown_at(&state, &outbox, waddle_server::time::now_ms())
                .await
                .expect("drain");
            assert_eq!(
                admin.take_removals(),
                vec![(
                    AdminCallSite::AuthorizationRevoked,
                    call.clone(),
                    identity.clone()
                )],
                "the original SFU must eject each of the departed credentials"
            );
        }

        let expired = second.expires_at.timestamp_millis() + 1;
        admin.observe(&binding, &second, "PA_expired");
        authority
            .reconcile_media_bindings(expired)
            .await
            .expect("reconcile at expiry");
        drain_bound_call_teardown_at(&state, &outbox, expired)
            .await
            .expect("drain at expiry");
        assert_eq!(
            admin.take_removals(),
            vec![(AdminCallSite::AuthorizationRevoked, call, identity)],
            "a connected holder outlives JWT expiry and must still be ejected"
        );
        assert_eq!(revocation_count(&database, &binding).await, 2);
    }

    #[tokio::test]
    async fn probe_room_webhooks_bypass_durable_call_processing() {
        let metrics = test_support::acquire().await;
        let secret = ApiSecret::from_text(SECRET).expect("secret");
        let config = SfuConfig {
            api_key: ApiKey::new(KEY),
            api_secret: secret.clone(),
            webhook_api_key: None,
            webhook_secret: secret,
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
        let sfu = Arc::new(LiveKitSfu::with_admin(config, Arc::new(EmptyAdmin)));
        let manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
            "tenantId": "example.com", "admins": [], "hostnames": ["example.com"], "calls": {"enabled": true}
        }))
        .expect("manifest");
        let (state, database, _) = websocket_state_with_durable_calls(
            descriptor,
            Arc::new(TenantSfu::new(sfu)),
            &manifest,
            None,
        )
        .await;
        // These events must not need a call binding or a delivery ledger.
        database.close().await.expect("close call database");
        let name = "waddle-probe-~55fb2d186c2c4491b60d8b497f5a9c8a";
        for event in [
            "room_started",
            "participant_joined",
            "participant_left",
            "room_finished",
        ] {
            assert_eq!(
                deliver(&state, serde_json::json!({
                    "event": event, "id": format!("EV_probe_{event}"),
                    "room": {"name": name, "sid": "RM_probe"},
                    "participant": {"identity": "caption-agent", "sid": "PA_probe", "kind": "AGENT"}
                })).await,
                StatusCode::OK,
                "{event}"
            );
        }
        assert_eq!(
            deliver(
                &state,
                serde_json::json!({
                    "event": "room_finished", "id": "EV_non_probe",
                    "room": {"name": "waddle-probe-fake@muc.example.com", "sid": "RM_other"}
                })
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let samples = metrics
            .counter_samples("waddle.call.webhook.events")
            .expect("webhook counter");
        assert!(
            samples.contains(&(
                4,
                vec![
                    ("event".into(), "unknown".into()),
                    ("outcome".into(), "probe_room".into()),
                    ("sfu".into(), "shared".into()),
                    ("tenant".into(), "unknown".into()),
                ],
            )),
            "{samples:?}"
        );
    }

    #[tokio::test]
    async fn clustered_terminal_sweep_defers_foreign_owner_and_clears_at_next_admission() {
        use waddle_server::call_binding::BindingEndReason;
        use waddle_server::test_support::{
            call_fixture_room_registry, drain_bound_call_teardown_at,
            drain_terminal_muji_at_admission,
        };
        use waddle_xmpp::muc::room_actor::{GetActiveMujiSessions, Join, UpsertMujiPresence};
        use waddle_xmpp::muc::room_registry_actor::{CreateRoom, WireClusteringClaims};
        use waddle_xmpp::ownership::{
            ClaimStore, Entity, EntityType, InProcessClaimStore, NodeIdentity, SharedNodeIdentity,
        };

        let config = SfuConfig {
            api_key: ApiKey::new(KEY),
            api_secret: ApiSecret::from_text(SECRET).expect("secret"),
            webhook_api_key: None,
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
        }))
        .expect("manifest");
        let (state, database, manager) =
            websocket_state_with_durable_calls(descriptor, provider, &manifest, None).await;

        let room: jid::BareJid = "sweep@muc.example.com".parse().expect("room");
        let call = CallId::try_new(room.to_string()).expect("call");
        let registry = call_fixture_room_registry(&state, &room);
        let claims = Arc::new(InProcessClaimStore::new());
        registry
            .ask(WireClusteringClaims {
                claim_store: claims.clone(),
                node_identity: SharedNodeIdentity::new(NodeIdentity::new("local", "one")),
                durable_store: None,
                rollout_backoff: None,
            })
            .await
            .expect("cluster wiring");
        let entity = Entity::new(EntityType::RoomActor, room.to_string());
        let foreign = NodeIdentity::new("foreign", "one");
        let epoch = claims
            .acquire(&entity, &foreign)
            .await
            .expect("foreign claim");

        let binding = manager.admit(&call, true).await.expect("admit");
        assert!(manager
            .end_confirmed(&binding, BindingEndReason::Completed)
            .await
            .expect("terminalize"));
        let outbox = manager.binding_outbox(&call).expect("owning outbox");
        assert!(manager.admit(&call, true).await.is_err(), "cleanup fence");

        let cleanup_row = || async {
            let connection = database.guard().await.expect("database");
            let mut rows = connection
                .query(
                    "SELECT status, attempt_count, next_attempt_at_ms FROM call_teardown_outbox WHERE binding_id=? AND action='muji_room_sweep'",
                    waddle_server::db_params![binding.id.to_string()],
                )
                .await
                .expect("cleanup query");
            let row = rows.next().await.expect("result").expect("sweep row");
            (
                row.get::<String>(0).expect("status"),
                row.get::<i64>(1).expect("attempts"),
                row.get::<Option<i64>>(2).expect("next due"),
            )
        };
        let (_, _, first_due) = cleanup_row().await;
        let mut due = first_due.expect("first due");
        // Repeated non-owner polls never consume attempts, even past the
        // usual attempt cap. Each releases for a short fixed interval.
        for _ in 0..20 {
            drain_bound_call_teardown_at(&state, &outbox, due)
                .await
                .expect("ownership deferral");
            let (status, attempts, next_due) = cleanup_row().await;
            assert_eq!(status, "queued");
            assert_eq!(attempts, 0);
            let next_due = next_due.expect("released due");
            assert!(next_due > due && next_due - due <= 15_000);
            due = next_due;
        }
        assert!(
            manager.admit(&call, true).await.is_err(),
            "foreign owner still has custody"
        );
        claims
            .release(&entity, &foreign, epoch)
            .await
            .expect("retire claim");

        // A remote handoff may be between releasing an old claim and
        // acquiring a new one, so clustered claimless absence is not
        // authority to conclude that the old roster was discarded.
        drain_bound_call_teardown_at(&state, &outbox, due)
            .await
            .expect("unloaded deferral");
        assert_eq!(cleanup_row().await.0, "queued");
        let actor = registry
            .ask(CreateRoom {
                room_jid: room.clone(),
                waddle_id: "fixture".into(),
                channel_id: "sweep".into(),
                config: waddle_xmpp::muc::RoomConfig::default(),
            })
            .await
            .expect("local owner");
        let occupant = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let alice: jid::FullJid = "alice@example.com/device".parse().expect("alice");
        actor
            .ask(Join {
                session: occupant,
                nick: "alice".into(),
                real_jid: alice.clone(),
                role: waddle_xmpp::Role::Participant,
                affiliation: waddle_xmpp::Affiliation::Member,
            })
            .await
            .expect("occupant");
        // Simulate a restored roster carrying the previous call ad.
        use waddle_xmpp::xep::xep0167::MediaKind;
        use waddle_xmpp::xep::xep0272::{Creator, Muji, MujiContent};
        actor
            .ask(UpsertMujiPresence {
                sender_jid: alice,
                occupant: Some(occupant),
                muji: Muji::with_contents(vec![MujiContent::new(
                    "audio",
                    Creator::Initiator,
                    MediaKind::Audio,
                )]),
            })
            .await
            .expect("upsert")
            .expect("advertisement");
        assert_eq!(
            actor
                .ask(GetActiveMujiSessions)
                .await
                .expect("active")
                .len(),
            1
        );
        // The owner path ignores the scheduled future deferral. The
        // guarded actor clear consumes exactly the prior binding row.
        drain_terminal_muji_at_admission(&state, &call)
            .await
            .expect("admission cleanup");
        assert!(actor
            .ask(GetActiveMujiSessions)
            .await
            .expect("active")
            .is_empty());
        let (status, attempts, _) = cleanup_row().await;
        assert_eq!(status, "done");
        assert_eq!(attempts, 0);
        let successor = manager.admit(&call, true).await.expect("new call");
        assert_ne!(successor.id, binding.id);
    }

    #[tokio::test]
    async fn room_finish_requires_the_current_durable_observed_incarnation() {
        let config = SfuConfig {
            api_key: ApiKey::new(KEY),
            api_secret: ApiSecret::from_text(SECRET).expect("secret"),
            webhook_api_key: None,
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
        let store = CallBindingStore::new(database.clone());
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
        let finish = |event_id: &str, sid: &str, timestamp: Option<i64>| {
            let mut event = serde_json::json!({
                "event":"room_finished", "id":event_id,
                "room":{"name":call.as_str(),"sid":sid}
            });
            if let Some(timestamp) = timestamp {
                event["createdAt"] = serde_json::json!(timestamp);
            }
            event
        };
        let first_admission_second = first.last_admitted_at_ms.div_euclid(1000);
        let ordered = Some(first_admission_second + 1);

        // Authentication precedes any lookup of durable active state. An
        // invalid delivery has the same result regardless of room existence.
        for room in [
            call.as_str(),
            "alice@example.com::webhook-absent",
            "alice@unserved.example::webhook-absent",
        ] {
            let event = serde_json::json!({
                "event":"room_finished", "id":"EV_unverified", "room":{"name":room,"sid":"RM_first"}
            });
            for auth in [None, Some("Bearer"), Some("Bearer malformed")] {
                assert_eq!(
                    deliver_raw(&state, event.to_string(), auth).await,
                    StatusCode::UNAUTHORIZED
                );
            }
            assert_eq!(
                deliver_signed(&state, event, "unrelated-fixture-secret-at-least-32-bytes").await,
                StatusCode::UNAUTHORIZED
            );
        }
        // Room-name events alone cannot establish durable incarnation proof.
        assert_eq!(
            deliver(&state, finish("EV_before_join", "RM_first", ordered)).await,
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

        // A provider's absence probe alone cannot end the room while a
        // locally admitted participant may still be connecting.
        assert_eq!(
            deliver(&state, finish("EV_participant_guard", "RM_first", ordered)).await,
            StatusCode::OK
        );
        assert!(store.active_binding(&call).await.expect("read").is_some());

        let leave = |event_id: &str, timestamp: Option<i64>| {
            let mut event = join(event_id, first.id, "RM_first");
            event["event"] = serde_json::json!("participant_left");
            if let Some(timestamp) = timestamp {
                event["createdAt"] = serde_json::json!(timestamp);
            }
            event
        };
        // Participant departure can clear the exact participant, but neither
        // timestamp ambiguity can conclude that the durable call has ended.
        let provider = manager
            .router()
            .bound_sfu(&call, first.id)
            .expect("bound SFU");
        assert_eq!(
            deliver(
                &state,
                leave("EV_same_second_leave", Some(first_admission_second))
            )
            .await,
            StatusCode::OK
        );
        assert!(store.active_binding(&call).await.expect("read").is_some());
        assert!(provider.service.participants_for_call(&call).is_empty());
        assert_eq!(
            deliver(&state, join("EV_missing_time_join", first.id, "RM_first")).await,
            StatusCode::OK
        );
        assert!(!provider.service.participants_for_call(&call).is_empty());
        assert_eq!(
            deliver(&state, leave("EV_missing_time_leave", None)).await,
            StatusCode::OK
        );
        assert!(store.active_binding(&call).await.expect("read").is_some());
        assert!(provider.service.participants_for_call(&call).is_empty());
        for (event_id, timestamp) in [
            ("EV_same_second_finish", Some(first_admission_second)),
            ("EV_missing_time_finish", None),
        ] {
            assert_eq!(
                deliver(&state, finish(event_id, "RM_first", timestamp)).await,
                StatusCode::OK
            );
            assert!(store.active_binding(&call).await.expect("read").is_some());
        }
        assert_eq!(
            deliver(&state, finish("EV_first_finish", "RM_first", ordered)).await,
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
            deliver(&state, finish("EV_late_finish", "RM_first", ordered)).await,
            StatusCode::OK
        );
        let current = store
            .active_binding(&call)
            .await
            .expect("read")
            .expect("successor");
        assert_eq!(current.id, successor.id);
        assert!(current.observed_room_sid.is_none());

        // A verified sender can retry an unavailable binding database.
        database.close().await.expect("close binding database");
        assert_eq!(
            deliver(&state, finish("EV_binding_db_closed", "RM_first", ordered)).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    #[tokio::test]
    async fn abandoned_unowned_provider_reservations_settle_before_custody_dead_letter() {
        use waddle_server::call_teardown_outbox::{
            CallTeardownIntent, CallTeardownStatus, TeardownTarget,
        };
        use waddle_server::test_support::drain_bound_call_teardown_at;
        use waddle_sfu::UnboundOccupantPolicy;
        let config = SfuConfig {
            api_key: ApiKey::new(KEY),
            api_secret: ApiSecret::from_text(SECRET).expect("secret"),
            webhook_api_key: None,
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
        for (name, raw) in [
            ("alice@example.com::abandoned", true),
            ("unloaded@muc.example.com", false),
        ] {
            let call = CallId::try_new(name).expect("call id");
            let binding = manager.admit(&call, true).await.expect("binding");
            let store = manager.binding_outbox(&call).expect("outbox");
            let intent_id = store
                .enqueue(CallTeardownIntent {
                    binding_id: Some(binding.id),
                    call_id: call.clone(),
                    target: TeardownTarget::Room,
                    generation: None,
                    room_sid: None,
                    occupant: None,
                    unbound_occupant: UnboundOccupantPolicy::Keep,
                    session: None,
                })
                .await
                .expect("persist unfenced intent");
            let created = store.find(&intent_id).await.unwrap().unwrap().created_at_ms;
            let connection = database.guard().await.expect("database");
            if raw {
                let departed = serde_json::to_string(&("dead-producer", "old-epoch"))
                    .expect("producer identity");
                connection
                    .execute(
                        "UPDATE call_teardown_outbox SET producing_node=? WHERE intent_id=?",
                        waddle_server::db_params![departed, intent_id.as_str()],
                    )
                    .await
                    .expect("simulate replacement replica");
            }
            connection.execute("UPDATE call_sfu_bindings SET provider_operation_token='crashed-rpc', provider_operation_key=?, provider_retry_after_ms=?, provider_operation_attempt=1 WHERE binding_id=?", waddle_server::db_params![intent_id.as_str(), chrono::Utc::now().timestamp_millis() + 60_000, binding.id.to_string()]).await.expect("abandoned provider operation");
            drop(connection);
            drain_bound_call_teardown_at(&state, &store, created)
                .await
                .expect("defer uncertain operation");
            assert!(
                manager.admit(&call, true).await.is_err(),
                "quarantine still fences admission"
            );
            let connection = database.guard().await.expect("database");
            connection
                .execute(
                    "UPDATE call_sfu_bindings SET provider_retry_after_ms=? WHERE binding_id=?",
                    waddle_server::db_params![
                        chrono::Utc::now().timestamp_millis() - 1,
                        binding.id.to_string()
                    ],
                )
                .await
                .expect("settlement elapsed");
            drop(connection);
            let next = store
                .find(&intent_id)
                .await
                .unwrap()
                .unwrap()
                .next_attempt_at_ms
                .expect("next due");
            drain_bound_call_teardown_at(&state, &store, next)
                .await
                .expect("settle without custody");
            assert_eq!(
                store.find(&intent_id).await.unwrap().unwrap().status,
                CallTeardownStatus::Queued,
                "outbox custody retention remains independent"
            );
            assert_eq!(
                manager
                    .admit(&call, true)
                    .await
                    .expect("admission reopened")
                    .id,
                binding.id
            );
        }
    }
}
