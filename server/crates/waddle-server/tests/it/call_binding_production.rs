//! Production WebSocket Jingle gate, continuation and durable binding manager.
#![cfg(feature = "test-support")]

mod admission_notices;
mod admission_races;
mod admit_deny;
mod call_token_refresh;
mod failed_start;
mod host_mute;
mod host_mute_visitors;
mod knock;
mod participant_binding;
pub(super) mod participant_notices;
mod relay_credentials;
mod shared_sfu_tenant_contracts;
mod slow_hangup;
mod viewer_admission;
mod visitor_hosts;
mod visitor_room_calls;
mod waiting_room_gate;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use minidom::Element;
use waddle_broker_core::identity::TenantId;
use waddle_server::audit_trail::{
    AccountSubject, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailStore,
    CallAuditEvent, CallEndReason, CallParticipant, ParticipantLeaveReason, RoomOccupant, SfuId,
};
use waddle_server::call_binding::{
    BindingEndReason, CallBinding, CallBindingStore, ProviderDescriptor, ProviderState,
};
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    dispatch_bound_iq, livekit_application_router, make_deployment_owner, register_test_connection,
    reload_tenants, seed_local_account, spawn_durable_call_maintenance,
    websocket_state_with_durable_calls, websocket_state_with_durable_calls_across_tenants,
    websocket_state_with_durable_calls_on_database, DurableCallTestConnection, WebSocketState,
};
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallBindingId, CallId, Identity, ListedRoom, LiveKitAdmin,
    LiveKitSfu, ParticipantAttributes, RoomOccupancy, SfuConfig, SfuError, SfuService, TenantSfu,
    TurnHost, TurnSharedSecret, WebsocketUrl,
};
use waddle_xmpp::registry::OutboundStanza;
use waddle_xmpp::xep::xep0167::opus_audio_description;
use waddle_xmpp::xep::xep0272::Muji;
use waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{
    Action, Content, ContentId, Creator, Description, Jingle, SessionId, Transport,
};

const PROVIDER_URL: &str = "wss://binding.example.test/";
const SECRET: &str = "test-only-livekit-secret-at-least-32-bytes";
const REPLACEMENT_URL: &str = "wss://dedicated-binding.example.test/";
const REPLACEMENT_SECRET: &str = "test-only-dedicated-secret-at-least-32-bytes";

struct ExpectedProvider {
    url: &'static str,
    secret: &'static str,
    token_ttl_seconds: u32,
}

const SHARED_PROVIDER: ExpectedProvider = ExpectedProvider {
    url: PROVIDER_URL,
    secret: SECRET,
    token_ttl_seconds: 60,
};
const DEDICATED_PROVIDER: ExpectedProvider = ExpectedProvider {
    url: REPLACEMENT_URL,
    secret: REPLACEMENT_SECRET,
    token_ttl_seconds: 600,
};
const DEDICATED_PROVIDER_WITH_CUSTOM_TTL: ExpectedProvider = ExpectedProvider {
    token_ttl_seconds: 240,
    ..DEDICATED_PROVIDER
};

type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;

#[derive(Default)]
struct CountingAdmin {
    room_lists: AtomicUsize,
    room_lookups: AtomicUsize,
    occupancy_probes: AtomicUsize,
    removed: std::sync::Mutex<Vec<Identity>>,
    /// What the provider lists; empty unless a test sets it.
    rooms: std::sync::Mutex<Vec<ListedRoom>>,
    live: std::sync::Mutex<std::collections::HashMap<CallId, Vec<waddle_sfu::LiveParticipant>>>,
    /// What happens while the provider answers its next occupancy probe.
    during_probe: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CountingAdmin {
    fn list(&self, rooms: Vec<ListedRoom>) {
        *self.rooms.lock().expect("rooms") = rooms;
    }

    fn set_live(&self, call: &CallId, participants: Vec<waddle_sfu::LiveParticipant>) {
        self.live
            .lock()
            .expect("live")
            .insert(call.clone(), participants);
    }

    fn on_next_occupancy_probe(&self, happens: impl FnOnce() + Send + 'static) {
        *self.during_probe.lock().expect("probe hook") = Some(Box::new(happens));
    }

    fn counts(&self) -> [usize; 3] {
        [
            self.room_lists.load(Ordering::SeqCst),
            self.room_lookups.load(Ordering::SeqCst),
            self.occupancy_probes.load(Ordering::SeqCst),
        ]
    }
}

impl LiveKitAdmin for CountingAdmin {
    fn list_rooms(&self, _site: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async {
            self.room_lists.fetch_add(1, Ordering::SeqCst);
            Ok(self.rooms.lock().expect("rooms").clone())
        })
    }

    fn lookup_room<'a>(
        &'a self,
        _site: AdminCallSite,
        call: &'a CallId,
    ) -> AdminFuture<'a, Option<ListedRoom>> {
        Box::pin(async move {
            self.room_lookups.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .rooms
                .lock()
                .expect("rooms")
                .iter()
                .find(|room| room.name.as_waddle() == Some(call))
                .cloned())
        })
    }

    fn remove_participant<'a>(
        &'a self,
        _: AdminCallSite,
        call: &'a CallId,
        identity: &'a Identity,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async move {
            self.removed
                .lock()
                .expect("removals")
                .push(identity.clone());
            if let Some(participants) = self.live.lock().expect("live").get_mut(call) {
                participants.retain(|participant| &participant.identity != identity);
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
        _: &'a Identity,
        _: waddle_sfu::MediaCapabilities,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> AdminFuture<'a, Vec<waddle_sfu::ParticipantPublications>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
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
            self.occupancy_probes.fetch_add(1, Ordering::SeqCst);
            let happens = self.during_probe.lock().expect("probe hook").take();
            if let Some(happens) = happens {
                happens();
            }
            Ok(RoomOccupancy {
                waddle: self
                    .live
                    .lock()
                    .expect("live")
                    .get(call)
                    .cloned()
                    .unwrap_or_default(),
                foreign: 0,
            })
        })
    }
}

fn provider() -> (ProviderDescriptor, Arc<TenantSfu>, Arc<CountingAdmin>) {
    provider_with_sink(None)
}

fn provider_with_sink(
    sink: Option<waddle_sfu::TeardownFailureSink>,
) -> (ProviderDescriptor, Arc<TenantSfu>, Arc<CountingAdmin>) {
    let config = SfuConfig {
        api_key: ApiKey::new("fixture-binding-key"),
        api_secret: ApiSecret::from_text(SECRET).expect("fixture secret"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text(SECRET).expect("fixture secret"),
        ws_url: WebsocketUrl::try_new(PROVIDER_URL.parse().expect("URL")).expect("endpoint"),
        turn_host: TurnHost::new("turn.example.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn-secret"),
        token_ttl: chrono::Duration::seconds(i64::from(SHARED_PROVIDER.token_ttl_seconds)),
        turn_ttl: chrono::Duration::seconds(60),
    };
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let admin = Arc::new(CountingAdmin::default());
    let mut livekit = LiveKitSfu::with_admin(config, Arc::clone(&admin) as Arc<dyn LiveKitAdmin>);
    if let Some(sink) = sink {
        livekit = livekit.with_teardown_failure_sink(sink);
    }
    let provider = Arc::new(TenantSfu::new(Arc::new(livekit)));
    (descriptor, provider, admin)
}

pub(super) fn manifest(enabled: bool) -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({"tenantId":"example.com", "admins":[], "hostnames":["example.com"], "calls":{"enabled":enabled}})).expect("manifest")
}

fn replacement_manifest() -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": "example.com",
        "admins": [],
        "hostnames": ["example.com"],
        "calls": {
            "enabled": true,
            "sfu": {
                "wsUrl": REPLACEMENT_URL,
                "apiKey": "fixture-dedicated-key",
                "apiSecretFile": "api-secret",
                "turnHost": "turn.example.test",
                "turnSharedSecretFile": "turn-secret"
            }
        }
    }))
    .expect("dedicated replacement manifest")
}

#[tokio::test]
async fn accepting_dedicated_credentials_rotate_only_after_table_publication() {
    let secrets = tempfile::tempdir().expect("secrets directory");
    let tenant_secrets = secrets.path().join("example.com");
    std::fs::create_dir(&tenant_secrets).expect("tenant secrets directory");
    let api_secret = tenant_secrets.join("api-secret");
    std::fs::write(&api_secret, REPLACEMENT_SECRET).expect("dedicated API secret");
    std::fs::write(tenant_secrets.join("turn-secret"), "fixture-turn-secret")
        .expect("dedicated TURN secret");
    let (descriptor, provider, _) = provider();
    let manifest = replacement_manifest();
    let (state, _, manager) = websocket_state_with_durable_calls(
        descriptor,
        provider,
        &manifest,
        Some(secrets.path().to_path_buf()),
    )
    .await;
    let call = call_id("credential-publication");
    let binding = manager.admit(&call, true).await.expect("binding");
    let provider = manager
        .router()
        .bound_sfu(&call, binding.id)
        .expect("provider");
    assert_eq!(
        provider.webhook_secret().as_bytes(),
        REPLACEMENT_SECRET.as_bytes()
    );

    // File changes alone are not an accepted configuration. Reconciliation
    // must not activate those secrets independently of the routing reloader.
    const ROTATED: &str = "test-only-dedicated-rotated-secret-at-least-32-bytes";
    std::fs::write(&api_secret, ROTATED).expect("candidate API secret");
    manager
        .refresh()
        .await
        .expect("refresh before table publication");
    assert_eq!(
        provider.webhook_secret().as_bytes(),
        REPLACEMENT_SECRET.as_bytes()
    );

    reload_tenants(&state, &[manifest]);
    manager
        .refresh()
        .await
        .expect("refresh after table publication");
    let after = manager
        .router()
        .bound_sfu(&call, binding.id)
        .expect("provider after rotation");
    assert!(
        Arc::ptr_eq(&provider, &after),
        "rotation retains incumbent registry"
    );
    assert_eq!(after.webhook_secret().as_bytes(), ROTATED.as_bytes());
}

fn jingle_iq(from: &FullJid, to: jid::Jid, sid: &str, action: Action, room: Option<&str>) -> Iq {
    let mut content = Content::new(Creator::Initiator, ContentId("audio".into()));
    content.description = Some(Description::Rtp(opus_audio_description()));
    content.transport = Some(Transport::Unknown(
        WaddleLiveKitTransport::Request.to_element(),
    ));
    let initiating = action == Action::SessionInitiate;
    let mut jingle = Jingle::new(action, SessionId(sid.into()));
    if initiating {
        jingle.initiator = Some(from.clone().into());
    }
    jingle.contents.push(content);
    let mut payload: Element = jingle.into();
    if let Some(room) = room {
        payload.append_child(Muji::for_room(room.parse().expect("room JID")).to_element());
    }
    Iq::Set {
        from: None,
        to: Some(to),
        id: format!("binding-{sid}"),
        payload,
    }
}

pub(super) fn call_id(sid: &str) -> CallId {
    CallId::try_new(format!("alice@example.com::{sid}")).expect("call ID")
}

fn assert_rejected(frames: &[String]) {
    assert!(
        frames.iter().any(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "iq" && element.attr("type") == Some("error")
            })
        }),
        "expected IQ error; got {frames:?}"
    );
}

pub(super) fn member(account: &FullJid, room_occupant: Option<RoomOccupant>) -> CallParticipant {
    CallParticipant::Member(AccountSubject {
        account: account.to_bare(),
        tenant: TenantId::parse("example.com").expect("tenant"),
        room_occupant,
    })
}

async fn audit_records(db: &Database, call: &CallId) -> Vec<AuditRecord> {
    AuditTrailStore::new(db.clone())
        .read_call_lifecycle(100)
        .await
        .expect("read owning tenant's audit trail")
        .into_iter()
        .filter(|record| record.call_id() == call)
        .collect()
}

async fn assert_started(db: &Database, binding: &CallBinding, starter: CallParticipant) {
    let records = audit_records(db, &binding.call_id).await;
    let started: Vec<_> = records
        .iter()
        .filter(|record| matches!(record.event(), CallAuditEvent::Started { .. }))
        .collect();
    assert_eq!(started.len(), 1, "one call start per binding");
    let record = started[0];
    assert_eq!(record.binding_id(), Some(binding.id));
    assert_eq!(
        record.correlation_id(),
        &waddle_sfu::CallCorrelationId::for_call(&binding.call_id)
    );
    assert_eq!(
        record.event(),
        &CallAuditEvent::Started {
            actor: AuditActor::Participant(starter),
            sfu: SfuId::from_uuid(binding.provider_id.as_uuid()),
            result: AuditResult::Succeeded,
        }
    );
}

async fn deliver_audit_webhook(
    app: &axum::Router,
    event: serde_json::Value,
) -> axum::http::StatusCode {
    use axum::body::Body;
    use axum::http::Request;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let body = event.to_string();
    let claims = serde_json::json!({
        "sha256": STANDARD.encode(Sha256::digest(body.as_bytes())),
        "exp": (chrono::Utc::now() + chrono::Duration::seconds(60)).timestamp(),
        "iat": chrono::Utc::now().timestamp(),
        "iss": "fixture-binding-key",
    });
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("sign fixture event");
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/livekit/webhook")
                .header("Host", "waddle.waddle-next.svc.cluster.local:3000")
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("webhook response")
        .status()
}

#[tokio::test]
async fn a_late_egress_webhook_is_ledgered_only_for_a_room_the_sender_carried() {
    let (descriptor, provider, _) = provider();
    let (state, database, manager) =
        websocket_state_with_durable_calls(descriptor, provider, &manifest(true), None).await;
    state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&state));
    let call = call_id("recording");
    let binding = manager.admit(&call, true).await.expect("admission");
    assert!(manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("end"));
    let completion = |room: &str| {
        serde_json::json!({
            "event": "egress_ended", "id": "EV_late_recording",
            "egressInfo": { "roomName": room }
        })
    };
    assert_eq!(
        deliver_audit_webhook(&app, completion("never@muc.example.com")).await,
        axum::http::StatusCode::UNAUTHORIZED
    );
    for _ in 0..2 {
        assert_eq!(
            deliver_audit_webhook(&app, completion(call.as_str())).await,
            axum::http::StatusCode::OK
        );
    }
    assert!(manager
        .resolve_existing(&call)
        .await
        .expect("check binding")
        .is_none());
    let conn = database.guard().await.expect("tenant ledger");
    let mut rows = conn.query(
        "SELECT status, attempt_count FROM webhook_deliveries WHERE event_id='example.com/EV_late_recording'",
        (),
    ).await.expect("lookup delivery");
    let delivery = rows.next().await.expect("delivery").expect("owner ledger");
    assert_eq!(delivery.get::<String>(0).expect("status"), "done");
    assert_eq!(delivery.get::<i64>(1).expect("attempts"), 1);
}

#[tokio::test]
async fn direct_call_audits_real_provider_join_and_departure_once_not_token_mint() {
    let (descriptor, provider, _) = provider();
    let (state, database, _) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        None,
    )
    .await;
    let lifecycle = &state.deps.app_state.node_lifecycle;
    lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&state));
    {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ws")
                    .header("Host", "waddle.waddle-next.svc.cluster.local:3000")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("tenant route response");
        assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    }
    seed_local_account(&state, "alice").await;
    seed_local_account(&state, "bob").await;
    let store = CallBindingStore::new(database.clone());
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let sid = "audit-direct-call";
    let call = call_id(sid);
    let binding = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            sid,
            Action::SessionInitiate,
            None,
        ),
        &call,
        SHARED_PROVIDER,
    )
    .await;
    let binding = store
        .binding(binding)
        .await
        .expect("binding lookup")
        .expect("committed binding");
    assert_started(&database, &binding, member(&alice, None)).await;
    assert_eq!(
        audit_records(&database, &call).await.len(),
        1,
        "minting a join token is not media-provider participation"
    );

    // Both peers are registered by the signaling exchange, but no media
    // participant is joined until an accepted provider observation.
    assert_eq!(
        assert_forwarded_bound_token(
            &state,
            &store,
            &bob,
            &alice,
            jingle_iq(&bob, alice.clone().into(), sid, Action::SessionAccept, None),
            &call,
            SHARED_PROVIDER,
        )
        .await,
        binding.id
    );
    assert_eq!(audit_records(&database, &call).await.len(), 1);

    let observed_at = chrono::Utc::now().timestamp();
    let observation = |event: &str, event_id: &str, occurred_at: i64| {
        serde_json::json!({
            "event": event,
            "id": event_id,
            "createdAt": occurred_at.to_string(),
            "room": {"name": call.as_str(), "sid": "RM_audit_direct"},
            "participant": {"identity": bob.as_str(), "sid": "PA_audit_bob",
                "attributes": {"waddle.call_binding_id": binding.id.as_uuid().to_string()}}
        })
    };
    let joined = observation("participant_joined", "EV_audit_join", observed_at);
    lifecycle.begin_fenced_recovery();
    assert_eq!(
        deliver_audit_webhook(&app, joined.clone()).await,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(audit_records(&database, &call).await.len(), 1);
    lifecycle.serve();

    database.guard().await.expect("tenant DB").execute(
        "CREATE TRIGGER fail_audit_append BEFORE INSERT ON audit_records BEGIN SELECT RAISE(ABORT, 'test audit append failed'); END",
        (),
    ).await.expect("inject audit write failure");
    assert_eq!(
        deliver_audit_webhook(&app, joined.clone()).await,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(audit_records(&database, &call).await.len(), 1);
    assert!(
        store
            .binding(binding.id)
            .await
            .expect("read binding")
            .expect("binding")
            .observed_room_sid
            .is_none(),
        "failed join audit must roll back the room proof"
    );
    database
        .guard()
        .await
        .expect("tenant DB")
        .execute("DROP TRIGGER fail_audit_append", ())
        .await
        .expect("restore audit store");

    assert_eq!(
        deliver_audit_webhook(&app, joined.clone()).await,
        axum::http::StatusCode::OK
    );
    assert_eq!(
        deliver_audit_webhook(&app, joined).await,
        axum::http::StatusCode::OK
    );
    // A distinct provider event ID can still redeliver the same media
    // incarnation. Its accepted transition must be idempotent by SID.
    assert_eq!(
        deliver_audit_webhook(
            &app,
            observation("participant_joined", "EV_audit_join_retry", observed_at)
        )
        .await,
        axum::http::StatusCode::OK
    );
    let records = audit_records(&database, &call).await;
    assert_eq!(records.len(), 2, "one start and one actual join");
    assert!(records.iter().any(|record| {
        record.binding_id() == Some(binding.id)
            && matches!(record.event(), CallAuditEvent::ParticipantJoined {actor: AuditActor::Service(AuditService::SfuWebhook), subject, media_access: Some(waddle_sfu::MediaAccess::Publisher), result: AuditResult::Succeeded} if subject == &member(&bob, None))
    }), "missing audited provider join: {records:?}");

    let left = observation("participant_left", "EV_audit_leave", observed_at + 1);
    database.guard().await.expect("tenant DB").execute(
        "CREATE TRIGGER fail_audit_append BEFORE INSERT ON audit_records BEGIN SELECT RAISE(ABORT, 'test audit append failed'); END",
        (),
    ).await.expect("inject departure audit write failure");
    assert_eq!(
        deliver_audit_webhook(&app, left.clone()).await,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(audit_records(&database, &call).await.len(), 2);
    assert!(
        provider
            .service
            .has_call_participant(&call, &Identity::from_jid(bob.clone())),
        "a failed departure audit must not be applied to the local projection"
    );
    database
        .guard()
        .await
        .expect("tenant DB")
        .execute("DROP TRIGGER fail_audit_append", ())
        .await
        .expect("restore audit store");

    assert_eq!(
        deliver_audit_webhook(&app, left.clone()).await,
        axum::http::StatusCode::OK
    );
    assert_eq!(
        deliver_audit_webhook(&app, left).await,
        axum::http::StatusCode::OK
    );
    assert_eq!(
        deliver_audit_webhook(
            &app,
            observation("participant_joined", "EV_audit_late_join", observed_at)
        )
        .await,
        axum::http::StatusCode::OK
    );
    let records = audit_records(&database, &call).await;
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event(), CallAuditEvent::ParticipantJoined { .. }))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event(), CallAuditEvent::ParticipantLeft { .. }))
            .count(),
        1
    );
    assert!(records.iter().any(|record| {
        record.binding_id() == Some(binding.id)
            && matches!(record.event(), CallAuditEvent::ParticipantLeft {actor: AuditActor::Service(AuditService::SfuWebhook), subject, sfu, result: AuditResult::Succeeded, reason: ParticipantLeaveReason::Left} if subject == &member(&bob, None) && *sfu == SfuId::from_uuid(binding.provider_id.as_uuid()))
    }), "missing audited provider departure: {records:?}");

    let bob_identity = Identity::from_jid(bob.clone());
    assert!(
        !provider.service.has_call_participant(&call, &bob_identity),
        "a delayed join receipt for the departed SID must not restore the local participant"
    );

    // The surviving direct call can observe a new media session for the
    // same admitted account. Redelivery of the ordinary earlier leave
    // must not remove this independently observed session.
    let mut reconnected = observation(
        "participant_joined",
        "EV_audit_reconnected",
        observed_at + 2,
    );
    reconnected["participant"]["sid"] = serde_json::json!("PA_audit_bob_reconnected");
    assert_eq!(
        deliver_audit_webhook(&app, reconnected).await,
        axum::http::StatusCode::OK
    );
    assert!(
        provider.service.has_call_participant(&call, &bob_identity),
        "the new provider observation restores the current media participant"
    );
    let after_reconnect = audit_records(&database, &call).await;
    assert_eq!(after_reconnect.len(), records.len() + 1);
    assert_eq!(
        deliver_audit_webhook(
            &app,
            observation(
                "participant_left",
                "EV_audit_leave_redelivery",
                observed_at + 1,
            ),
        )
        .await,
        axum::http::StatusCode::OK
    );
    assert_eq!(audit_records(&database, &call).await, after_reconnect);
    assert!(
        provider.service.has_call_participant(&call, &bob_identity),
        "redelivery of a completed leave must not clear a later media session"
    );
}

/// The owning-tenant authority seam on its own, with separately served owner
/// and home databases. A visitor's whole way into a call, over the
/// WebSocket, is in `visitor_room_calls`.
#[tokio::test]
async fn visitor_lifecycle_is_attributed_to_home_but_written_only_to_call_owner() {
    use waddle_server::audit_trail::ParticipantObservation;
    use waddle_server::test_support::{
        accept_call_participant_observation, publish_authorized_call_participant,
    };
    use waddle_sfu::{ObservedCallSids, ParticipantSid, RoomSid};
    use waddle_xmpp_core::OccupancySessionGeneration;

    let owner_db = Database::in_memory("audit-owner").await.expect("owner DB");
    let visitor_db = Database::in_memory("audit-visitor")
        .await
        .expect("visitor DB");
    let visitor_manifest: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": "visitor.example",
        "admins": [],
        "hostnames": ["visitor.example"],
        "calls": {"enabled": true}
    }))
    .expect("visitor manifest");
    let (descriptor, provider, _) = provider();
    let (state, owner_db, _manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        provider,
        &manifest(true),
        Default::default(),
        owner_db,
        Duration::from_secs(60),
        &[(visitor_manifest, visitor_db.clone())],
    )
    .await;
    let visitor_home = TenantId::parse("visitor.example").expect("visitor tenant");
    let home = state
        .deps
        .app_state
        .tenant_runtime(&visitor_home)
        .expect("visitor runtime");
    assert!(
        home.has_own_services(),
        "test must use a separate home database"
    );
    let visitor: FullJid = "bob@visitor.example/web".parse().expect("visitor JID");
    let room: jid::BareJid = "visitor-audit@muc.example.com".parse().expect("owner room");
    let call = CallId::try_new(room.as_str()).expect("room call");
    let identity = Identity::from_jid(visitor.clone());
    let generation = OccupancySessionGeneration::mint();
    let binding = publish_authorized_call_participant(&state, &call, &identity, generation).await;
    let subject = CallParticipant::Visitor(AccountSubject {
        account: visitor.to_bare(),
        tenant: visitor_home,
        room_occupant: Some(RoomOccupant {
            room: room.clone(),
            occupant_id: waddle_xmpp::xep::xep0421::generate_occupant_id(
                &visitor.to_bare(),
                &room,
                &state.deps.occupant_id_secret,
            ),
        }),
    });
    assert_started(&owner_db, &binding, subject.clone()).await;
    let evidence = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("RM_visitor").expect("room SID")),
        participant_sid: Some(ParticipantSid::try_new("PA_visitor").expect("participant SID")),
        media_generation: Some(generation),
        observed_event_at: None,
    };
    assert_eq!(
        accept_call_participant_observation(&state, &binding, &identity, &evidence, None).await,
        ParticipantObservation::Applied
    );
    assert_eq!(
        accept_call_participant_observation(
            &state,
            &binding,
            &identity,
            &evidence,
            Some(ParticipantLeaveReason::Left)
        )
        .await,
        ParticipantObservation::Applied
    );
    let records = audit_records(&owner_db, &call).await;
    assert_eq!(records.len(), 3);
    assert!(records.iter().any(|r| {
        r.binding_id() == Some(binding.id)
            && matches!(r.event(), CallAuditEvent::ParticipantJoined {subject: actual, ..} if actual == &subject)
    }));
    assert!(records.iter().any(|r| {
        r.binding_id() == Some(binding.id)
            && matches!(r.event(), CallAuditEvent::ParticipantLeft {subject: actual, reason: ParticipantLeaveReason::Left, ..} if actual == &subject)
    }));
    assert!(
        AuditTrailStore::new(visitor_db)
            .read_call_lifecycle(100)
            .await
            .expect("home audit")
            .is_empty(),
        "visitor's actions must not leak to their home trail"
    );
}

#[tokio::test]
async fn forced_direct_drain_sends_xep0166_expired_to_both_local_peers() {
    use waddle_xmpp::xep::xep0166::NS_JINGLE;

    let (descriptor, provider, admin) = provider();
    let (state, database, manager) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        None,
    )
    .await;
    let store = CallBindingStore::new(database.clone());
    seed_local_account(&state, "alice").await;
    seed_local_account(&state, "bob").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let sid = "forced-direct-drain";
    let call = call_id(sid);
    let binding_id = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            sid,
            Action::SessionInitiate,
            None,
        ),
        &call,
        SHARED_PROVIDER,
    )
    .await;
    assert_eq!(
        assert_forwarded_bound_token(
            &state,
            &store,
            &bob,
            &alice,
            jingle_iq(&bob, alice.clone().into(), sid, Action::SessionAccept, None),
            &call,
            SHARED_PROVIDER,
        )
        .await,
        binding_id
    );
    let participants = provider.service.participants_for_call(&call);
    assert_eq!(participants.len(), 2);
    assert!(participants.contains(&Identity::from_jid(alice.clone())));
    assert!(participants.contains(&Identity::from_jid(bob.clone())));

    // Install live outbound endpoints after forwarding the two handshakes.
    // The drain has to notify these exact, locally hosted resources.
    let (alice_tx, mut alice_rx) = tokio::sync::mpsc::channel(8);
    let (bob_tx, mut bob_rx) = tokio::sync::mpsc::channel(8);
    register_test_connection(&state, &alice, alice_tx).await;
    register_test_connection(&state, &bob, bob_tx).await;

    reload_tenants(&state, &[manifest(false)]);
    manager
        .refresh()
        .await
        .expect("begin draining the shared SFU");
    let binding = store
        .binding(binding_id)
        .await
        .expect("read binding")
        .expect("live binding");
    assert!(matches!(
        store
            .provider(binding.provider_id)
            .await
            .expect("provider")
            .expect("provider record")
            .state,
        ProviderState::Draining { .. }
    ));
    // Make the fixture's drain deadline due without waiting the configured
    // minute. The maintenance pass still proves provider absence and commits
    // the real terminal binding before it publishes the wire notifications.
    database.guard().await.expect("database").execute(
        "UPDATE call_sfu_providers SET drain_deadline_ms=created_at_ms WHERE provider_id=? AND state='draining'",
        waddle_server::db_params![binding.provider_id.to_string()],
    ).await.expect("advance drain deadline");
    let lookups_before = admin.counts()[1];
    let _stop = spawn_durable_call_maintenance(&state, &manager).drop_guard();

    async fn receive_termination(
        receiver: &mut tokio::sync::mpsc::Receiver<OutboundStanza>,
        from: &FullJid,
        to: &FullJid,
        sid: &str,
    ) {
        let frame = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let outbound = receiver.recv().await.expect("peer connection open");
                if let waddle_xmpp::Stanza::Iq(iq) = outbound.stanza {
                    let element = Element::from(*iq);
                    if element.get_child("jingle", NS_JINGLE).is_some() {
                        break String::from(&element);
                    }
                }
            }
        })
        .await
        .expect("drained peer receives Jingle termination");
        let element: Element = frame.parse().expect("wire IQ parses");
        assert_eq!(element.attr("type"), Some("set"));
        assert_eq!(element.attr("from"), Some(from.as_str()));
        assert_eq!(element.attr("to"), Some(to.as_str()));
        let jingle = element
            .get_child("jingle", NS_JINGLE)
            .expect("XEP-0166 Jingle");
        assert_eq!(jingle.attr("action"), Some("session-terminate"));
        assert_eq!(jingle.attr("sid"), Some(sid));
        let reason = jingle
            .get_child("reason", NS_JINGLE)
            .expect("termination reason");
        assert!(reason.get_child("expired", NS_JINGLE).is_some());
        assert_eq!(
            reason
                .get_child("text", NS_JINGLE)
                .expect("drain reason text")
                .text(),
            "sfu_drained"
        );
    }

    tokio::join!(
        receive_termination(&mut alice_rx, &bob, &alice, sid),
        receive_termination(&mut bob_rx, &alice, &bob, sid)
    );
    let terminal = store
        .binding(binding_id)
        .await
        .expect("read terminal binding")
        .expect("binding history");
    assert_eq!(
        terminal.end.expect("durable termination").reason,
        BindingEndReason::SfuDrained
    );
    let records = audit_records(&database, &call).await;
    assert!(
        records.iter().any(|record| {
            record.binding_id() == Some(binding_id)
                && matches!(
                    record.event(),
                    CallAuditEvent::Ended {
                        sfu,
                        reason: CallEndReason::SfuDrained,
                        result: AuditResult::Succeeded,
                        ..
                    } if *sfu == SfuId::from_uuid(binding.provider_id.as_uuid())
                )
        }),
        "confirmed production drain must commit its audit event: {records:?}"
    );
    assert!(
        admin.counts()[1] > lookups_before,
        "provider absence was actually checked"
    );
}

async fn assert_never_bound(db: &Database, call: &CallId) {
    let conn = db.guard().await.expect("tenant DB");
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM call_sfu_bindings WHERE call_id=?",
            waddle_server::db_params![call.as_str()],
        )
        .await
        .expect("inspect binding history");
    let count: i64 = rows
        .next()
        .await
        .expect("query count")
        .expect("count row")
        .get(0)
        .expect("count");
    assert_eq!(
        count, 0,
        "denied call must never create even a terminal binding"
    );
}

async fn assert_forwarded_bound_token(
    state: &WebSocketState,
    store: &CallBindingStore,
    from: &FullJid,
    to: &FullJid,
    request: Iq,
    call: &CallId,
    expected_provider: ExpectedProvider,
) -> CallBindingId {
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<OutboundStanza>(8);
    let _owner = register_test_connection(state, to, sender).await;
    // Inspect the durable row when the peer receives the token, concurrently
    // with dispatch. A pure Jingle handler mint would have no such row.
    let receive = async {
        let forwarded = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let sent = receiver.recv().await.expect("peer connection open");
                if let waddle_xmpp::Stanza::Iq(iq) = sent.stanza {
                    if matches!(*iq, Iq::Set { .. }) {
                        break Element::from(*iq);
                    }
                }
            }
        })
        .await
        .expect("peer receives Jingle IQ");
        let binding = store
            .active_binding(call)
            .await
            .expect("read durable binding")
            .expect("binding committed before publication");
        let transport = forwarded
            .children()
            .find(|child| child.name() == "jingle")
            .and_then(|jingle| jingle.children().find(|child| child.name() == "content"))
            .and_then(|content| content.children().find(|child| child.name() == "transport"))
            .expect("forwarded media transport");
        assert_eq!(transport.attr("url"), Some(expected_provider.url));
        assert_eq!(transport.attr("room"), Some(call.as_str()));
        let jwt = transport
            .children()
            .find(|child| child.name() == "token")
            .expect("join token")
            .text();
        #[derive(serde::Deserialize)]
        struct Claims {
            attributes: ParticipantAttributes,
            iat: i64,
            exp: i64,
        }
        let claims = jsonwebtoken::decode::<Claims>(
            &jwt,
            &jsonwebtoken::DecodingKey::from_secret(expected_provider.secret.as_bytes()),
            &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
        )
        .expect("verify token")
        .claims;
        assert_eq!(claims.attributes.binding_id, Some(binding.id));
        assert_eq!(
            claims.exp - claims.iat,
            i64::from(expected_provider.token_ttl_seconds),
        );
        binding.id
    };
    let (replies, binding) = tokio::join!(dispatch_bound_iq(state, from, request), receive);
    assert!(
        replies.iter().all(|frame| !frame
            .parse::<Element>()
            .is_ok_and(|element| element.attr("type") == Some("error"))),
        "forwarded request failed: {replies:?}"
    );
    binding
}

#[tokio::test]
async fn cold_manager_restart_restores_dedicated_incumbent_and_preserves_configured_drain_deadline()
{
    use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
    use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

    let fixture = tempfile::tempdir().expect("fixture directory");
    let path = fixture.path().join("tenant.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("tenant baseline");
    let options = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let secrets = fixture.path().join("secrets");
    let tenant_secrets = secrets.join("example.com");
    std::fs::create_dir_all(&tenant_secrets).expect("dedicated secrets directory");
    std::fs::write(tenant_secrets.join("api-secret"), REPLACEMENT_SECRET)
        .expect("dedicated API secret");
    std::fs::write(tenant_secrets.join("turn-secret"), "fixture-turn-secret")
        .expect("dedicated TURN secret");
    let configured_drain = Duration::from_secs(137);
    let mut dedicated_manifest = replacement_manifest();
    let sfu = dedicated_manifest
        .calls
        .as_mut()
        .expect("calls")
        .sfu
        .as_mut()
        .expect("dedicated SFU");
    sfu.token_ttl_seconds = Some(DEDICATED_PROVIDER_WITH_CUSTOM_TTL.token_ttl_seconds);
    sfu.turn_ttl_seconds = Some(1800);
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let sid = "cold-restart-incumbent";
    let call = call_id(sid);

    let (old_binding, old_provider) = {
        let db = Database::from_tenant_db(
            "cold-call-manager",
            TenantDb::open(&path, options.clone())
                .await
                .expect("open tenant"),
        );
        let (descriptor, shared, _) = provider();
        let (state, database, manager) = websocket_state_with_durable_calls_on_database(
            descriptor,
            Arc::clone(&shared),
            &dedicated_manifest,
            Some(secrets.clone()),
            db,
            configured_drain,
        )
        .await;
        seed_local_account(&state, "alice").await;
        seed_local_account(&state, "bob").await;
        let store = CallBindingStore::new(database.clone());
        let binding = assert_forwarded_bound_token(
            &state,
            &store,
            &alice,
            &bob,
            jingle_iq(
                &alice,
                bob.clone().into(),
                sid,
                Action::SessionInitiate,
                None,
            ),
            &call,
            DEDICATED_PROVIDER_WITH_CUSTOM_TTL,
        )
        .await;
        let binding = store
            .binding(binding)
            .await
            .expect("lookup")
            .expect("binding");
        let before = waddle_server::time::now_ms();
        reload_tenants(&state, &[manifest(true)]);
        manager.refresh().await.expect("switch to shared provider");
        let after = waddle_server::time::now_ms();
        let historical = store
            .provider(binding.provider_id)
            .await
            .expect("lookup")
            .expect("provider");
        let ProviderState::Draining { deadline_ms } = historical.state else {
            panic!("old dedicated endpoint must drain");
        };
        let configured_ms = i64::try_from(configured_drain.as_millis()).expect("duration");
        assert!(
            (before + configured_ms..=after + configured_ms).contains(&deadline_ms),
            "the manager must persist the configured drain interval, not its default: {deadline_ms}"
        );
        let concrete = manager
            .router()
            .bound_sfu(&call, binding.id)
            .expect("retained route");
        assert_eq!(concrete.endpoint().as_str(), REPLACEMENT_URL);
        assert!(!Arc::ptr_eq(&concrete, &shared));

        // End the first runtime and close its database owner, rather than
        // opening another handle to an in-process cached owner. The next
        // fixture constructs a new resolver, router, manager, and dispatcher.
        drop(concrete);
        drop(store);
        drop(manager);
        drop(state);
        database.close().await.expect("close first database owner");
        (binding, historical)
    };

    let reopened = Database::from_tenant_db(
        "cold-call-manager-restarted",
        TenantDb::open(&path, options)
            .await
            .expect("reopen same tenant file"),
    );
    let (descriptor, fresh_shared, _) = provider();
    let (state, database, manager) = websocket_state_with_durable_calls_on_database(
        descriptor,
        Arc::clone(&fresh_shared),
        &manifest(true),
        Some(secrets),
        reopened,
        Duration::from_secs(911),
    )
    .await;
    let store = CallBindingStore::new(database);
    assert_eq!(
        manager
            .resolve_existing(&call)
            .await
            .expect("rehydrate binding"),
        Some(old_binding.clone())
    );
    assert_eq!(
        store
            .provider(old_binding.provider_id)
            .await
            .expect("provider lookup"),
        Some(old_provider),
        "reboot with a changed drain duration cannot reset an existing deadline"
    );
    let retained = manager
        .router()
        .bound_sfu(&call, old_binding.id)
        .expect("recovered concrete route");
    assert_eq!(retained.endpoint().as_str(), REPLACEMENT_URL);
    assert!(!Arc::ptr_eq(&retained, &fresh_shared));
    let ttl = chrono::Duration::seconds(1800);
    let before = chrono::Utc::now();
    let credential = retained
        .service
        .issue_turn_credentials(&Identity::from_jid(alice.clone()))
        .expect("retained relay credential");
    assert!((before + ttl..=chrono::Utc::now() + ttl).contains(&credential.expires_at));

    // Pending invite state is process-local, so let the client initiate again
    // with the same call identity. The real WebSocket Jingle continuation
    // must mint with the rehydrated provider key and original binding UUID.
    assert_eq!(
        assert_forwarded_bound_token(
            &state,
            &store,
            &alice,
            &bob,
            jingle_iq(
                &alice,
                bob.clone().into(),
                sid,
                Action::SessionInitiate,
                None
            ),
            &call,
            DEDICATED_PROVIDER_WITH_CUSTOM_TTL,
        )
        .await,
        old_binding.id
    );
    let fresh = call_id("cold-restart-fresh");
    let fresh_id = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            "cold-restart-fresh",
            Action::SessionInitiate,
            None,
        ),
        &fresh,
        SHARED_PROVIDER,
    )
    .await;
    assert_ne!(fresh_id, old_binding.id);
    assert!(Arc::ptr_eq(
        &manager
            .router()
            .bound_sfu(&fresh, fresh_id)
            .expect("fresh route"),
        &fresh_shared
    ));
}

/// A 1:1 hang-up IQ: `session-terminate` with reason `success`.
fn hang_up(from: &FullJid, to: &FullJid, sid: &str) -> Iq {
    let mut payload: Element = Jingle::new(Action::SessionTerminate, SessionId(sid.into())).into();
    payload.append_child(
        Element::builder("reason", waddle_xmpp::xep::xep0166::NS_JINGLE)
            .append(Element::builder("success", waddle_xmpp::xep::xep0166::NS_JINGLE).build())
            .build(),
    );
    Iq::Set {
        from: Some(from.clone().into()),
        to: Some(to.clone().into()),
        id: format!("hang-up-{sid}"),
        payload,
    }
}

/// What reaches `peer`'s connection while `from` sends `request`: the
/// first Jingle `session-terminate`, if one arrives within a second.
async fn terminate_reaching(
    state: &WebSocketState,
    from: &FullJid,
    peer: &FullJid,
    request: Iq,
) -> (Vec<String>, Option<Element>) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<OutboundStanza>(8);
    let _owner = register_test_connection(state, peer, sender).await;
    let receive = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let outbound = receiver.recv().await.expect("peer connection open");
                if let waddle_xmpp::Stanza::Iq(iq) = outbound.stanza {
                    let element = Element::from(*iq);
                    if element
                        .get_child("jingle", waddle_xmpp::xep::xep0166::NS_JINGLE)
                        .is_some_and(|jingle| jingle.attr("action") == Some("session-terminate"))
                    {
                        break element;
                    }
                }
            }
        })
        .await
        .ok()
    };
    tokio::join!(dispatch_bound_iq(state, from, request), receive)
}

#[tokio::test]
async fn a_one_to_one_hang_up_right_after_a_restart_reaches_the_peer() {
    // #3719: the registry of who is in a 1:1 call is in memory and starts
    // empty after a restart. The durable binding still says who was let in.
    use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
    use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

    let fixture = tempfile::tempdir().expect("fixture directory");
    let path = fixture.path().join("tenant.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("tenant baseline");
    let options = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let carol: FullJid = "carol@example.com/web".parse().expect("carol");
    let sid = "hang-up-after-restart";
    let call = call_id(sid);

    {
        let db = Database::from_tenant_db(
            "hang-up-before-restart",
            TenantDb::open(&path, options.clone())
                .await
                .expect("open tenant"),
        );
        let (descriptor, shared, _) = provider();
        let (state, database, manager) = websocket_state_with_durable_calls_on_database(
            descriptor,
            Arc::clone(&shared),
            &manifest(true),
            None,
            db,
            Duration::from_secs(60),
        )
        .await;
        for account in ["alice", "bob", "carol"] {
            seed_local_account(&state, account).await;
        }
        let store = CallBindingStore::new(database.clone());
        let initiate = jingle_iq(
            &alice,
            bob.clone().into(),
            sid,
            Action::SessionInitiate,
            None,
        );
        let binding = assert_forwarded_bound_token(
            &state,
            &store,
            &alice,
            &bob,
            initiate,
            &call,
            SHARED_PROVIDER,
        )
        .await;
        let accept = jingle_iq(&bob, alice.clone().into(), sid, Action::SessionAccept, None);
        assert_eq!(
            assert_forwarded_bound_token(
                &state,
                &store,
                &bob,
                &alice,
                accept,
                &call,
                SHARED_PROVIDER
            )
            .await,
            binding
        );
        // Both are in the call's media when the server goes down.
        let app = livekit_application_router(Arc::clone(&state));
        for (who, participant) in [(&alice, "PA_alice"), (&bob, "PA_bob")] {
            assert_eq!(
                deliver_audit_webhook(
                    &app,
                    restart_media("participant_joined", who, participant, &call, binding)
                )
                .await,
                axum::http::StatusCode::OK
            );
        }
        drop(app);
        drop(store);
        drop(manager);
        drop(state);
        database.close().await.expect("close first database owner");
    }

    let reopened = Database::from_tenant_db(
        "hang-up-after-restart",
        TenantDb::open(&path, options)
            .await
            .expect("reopen same tenant file"),
    );
    let (descriptor, fresh_shared, _) = provider();
    let (state, _database, _manager) = websocket_state_with_durable_calls_on_database(
        descriptor,
        Arc::clone(&fresh_shared),
        &manifest(true),
        None,
        reopened,
        Duration::from_secs(60),
    )
    .await;
    assert!(
        fresh_shared.service.direct_call_parties(&call).is_empty(),
        "the restarted server knows no party of the call yet"
    );

    // Someone who was never let into the call cannot end it for the others.
    let (replies, forwarded) =
        terminate_reaching(&state, &carol, &bob, hang_up(&carol, &bob, sid)).await;
    assert!(
        forwarded.is_none(),
        "an outsider's hang-up must not reach bob"
    );
    assert_rejected(&replies);

    let (replies, forwarded) =
        terminate_reaching(&state, &alice, &bob, hang_up(&alice, &bob, sid)).await;
    let forwarded = forwarded.expect("alice's hang-up reaches bob");
    assert_eq!(forwarded.attr("from"), Some(alice.as_str()));
    assert_eq!(forwarded.attr("to"), Some(bob.as_str()));
    let jingle = forwarded
        .get_child("jingle", waddle_xmpp::xep::xep0166::NS_JINGLE)
        .expect("Jingle payload");
    assert_eq!(jingle.attr("sid"), Some(sid));
    assert!(
        replies.is_empty(),
        "bob's client answers the forwarded terminate, not the server: {replies:?}"
    );

    // Bob, who answered, can end it for alice as well.
    let (replies, forwarded) =
        terminate_reaching(&state, &bob, &alice, hang_up(&bob, &alice, sid)).await;
    assert!(
        forwarded.is_some(),
        "the responder's hang-up reaches alice: {replies:?}"
    );
}

/// A LiveKit media event of the 1:1 restart test.
fn restart_media(
    event: &str,
    who: &FullJid,
    participant_sid: &str,
    call: &CallId,
    binding: CallBindingId,
) -> serde_json::Value {
    serde_json::json!({
        "event": event,
        "id": format!("EV_{event}_{participant_sid}"),
        "createdAt": chrono::Utc::now().timestamp().to_string(),
        "room": {"name": call.as_str(), "sid": "RM_restart"},
        "participant": {
            "identity": who.as_str(),
            "sid": participant_sid,
            "attributes": {"waddle.call_binding_id": binding.as_uuid().to_string()}
        }
    })
}

#[tokio::test]
async fn direct_policy_and_rate_refusals_do_not_probe_or_bind_provider() {
    use waddle_xmpp::protocol::handlers::session_initiate_rate_limit::DEFAULT_MAX_INITIATES;

    let (descriptor, provider, admin) = provider();
    let (state, database, manager) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        None,
    )
    .await;
    seed_local_account(&state, "alice").await;
    seed_local_account(&state, "bob").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let store = CallBindingStore::new(database.clone());
    let control = call_id("direct-control");
    let control_binding = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            "direct-control",
            Action::SessionInitiate,
            None,
        ),
        &control,
        SHARED_PROVIDER,
    )
    .await;
    assert!(manager
        .router()
        .bound_sfu(&control, control_binding)
        .is_some());
    assert!(provider
        .service
        .has_call_participant(&control, &Identity::from_jid(alice.clone())));
    let provider_counts = admin.counts();

    reload_tenants(&state, &[manifest(false)]);
    manager.refresh().await.expect("disable calls");
    for n in 1..DEFAULT_MAX_INITIATES {
        let sid = format!("direct-policy-denied-{n}");
        let call = call_id(&sid);
        let frames = dispatch_bound_iq(
            &state,
            &alice,
            jingle_iq(
                &alice,
                bob.clone().into(),
                &sid,
                Action::SessionInitiate,
                None,
            ),
        )
        .await;
        assert_rejected(&frames);
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("calls are not available on this server")),
            "must reach owning-tenant policy denial: {frames:?}"
        );
        assert_never_bound(&database, &call).await;
        assert!(provider.service.participants_for_call(&call).is_empty());
        assert_eq!(admin.counts(), provider_counts);
    }
    reload_tenants(&state, &[manifest(true)]);
    manager.refresh().await.expect("enable calls");
    let sid = "direct-rate-denied";
    let call = call_id(sid);
    let frames = dispatch_bound_iq(
        &state,
        &alice,
        jingle_iq(&alice, bob.into(), sid, Action::SessionInitiate, None),
    )
    .await;
    assert_rejected(&frames);
    assert!(
        frames
            .iter()
            .any(|frame| frame.contains("session-initiate rate limit exceeded")),
        "must exhaust the real direct initiate budget: {frames:?}"
    );
    assert_never_bound(&database, &call).await;
    assert!(provider.service.participants_for_call(&call).is_empty());
    assert_eq!(
        admin.counts(),
        provider_counts,
        "rejected direct calls cannot touch provider admin APIs"
    );
}

#[tokio::test]
async fn strict_jingle_admission_persists_before_delivery_and_retains_incumbent_through_replacement_and_disable(
) {
    let secrets = tempfile::tempdir().expect("secrets directory");
    let tenant_secrets = secrets.path().join("example.com");
    std::fs::create_dir(&tenant_secrets).expect("tenant secrets directory");
    std::fs::write(tenant_secrets.join("api-secret"), REPLACEMENT_SECRET)
        .expect("replacement API secret");
    std::fs::write(tenant_secrets.join("turn-secret"), "fixture-turn-secret")
        .expect("replacement TURN secret");
    let (descriptor, provider, _) = provider();
    let (state, binding_database, manager) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        Some(secrets.path().to_path_buf()),
    )
    .await;
    let store = CallBindingStore::new(binding_database.clone());
    seed_local_account(&state, "alice").await;
    seed_local_account(&state, "bob").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");

    // An unsolicited accept cannot create a call, even when the tenant
    // has an available provider. Nor can Muji create one for a non-occupant.
    let no_invite = call_id("no-invite");
    let rejected = dispatch_bound_iq(
        &state,
        &bob,
        jingle_iq(
            &bob,
            alice.clone().into(),
            "no-invite",
            Action::SessionAccept,
            None,
        ),
    )
    .await;
    assert_rejected(&rejected);
    assert_never_bound(&binding_database, &no_invite).await;
    let room = "unjoined@muc.example.com";
    let rejected = dispatch_bound_iq(
        &state,
        &alice,
        jingle_iq(
            &alice,
            "calls.example.com".parse().expect("mixer"),
            "unjoined",
            Action::SessionInitiate,
            Some(room),
        ),
    )
    .await;
    assert_rejected(&rejected);
    assert_never_bound(
        &binding_database,
        &CallId::try_new(room).expect("room call"),
    )
    .await;

    let original = call_id("incumbent");
    let first = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            "incumbent",
            Action::SessionInitiate,
            None,
        ),
        &original,
        SHARED_PROVIDER,
    )
    .await;
    let binding = store
        .binding(first)
        .await
        .expect("binding")
        .expect("persisted");
    let accepting = store
        .provider(binding.provider_id)
        .await
        .expect("provider")
        .expect("provider record");
    assert_eq!(accepting.state, ProviderState::Accepting);
    assert!(Arc::ptr_eq(
        &manager
            .router()
            .bound_sfu(&original, first)
            .expect("bound provider"),
        &provider
    ));

    // A new accepted endpoint takes fresh calls, but does not re-route
    // the original pending invite (even when the current SFU is disabled).
    reload_tenants(&state, &[replacement_manifest()]);
    manager.refresh().await.expect("refresh replaced endpoint");
    let fresh_on_replacement = call_id("replacement");
    let replacement = assert_forwarded_bound_token(
        &state,
        &store,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            "replacement",
            Action::SessionInitiate,
            None,
        ),
        &fresh_on_replacement,
        DEDICATED_PROVIDER,
    )
    .await;
    let replacement = store
        .binding(replacement)
        .await
        .expect("lookup")
        .expect("replacement binding");
    assert_ne!(binding.provider_id, replacement.provider_id);
    assert!(matches!(
        store
            .provider(binding.provider_id)
            .await
            .expect("provider")
            .expect("old provider")
            .state,
        ProviderState::Draining { .. }
    ));

    reload_tenants(&state, &[manifest(false)]);
    manager.refresh().await.expect("refresh disabled policy");
    assert!(matches!(
        store
            .provider(binding.provider_id)
            .await
            .expect("provider")
            .expect("provider record")
            .state,
        ProviderState::Draining { .. }
    ));
    let fresh = call_id("disabled");
    let rejected = dispatch_bound_iq(
        &state,
        &alice,
        jingle_iq(
            &alice,
            bob.clone().into(),
            "disabled",
            Action::SessionInitiate,
            None,
        ),
    )
    .await;
    assert_rejected(&rejected);
    assert_never_bound(&binding_database, &fresh).await;

    // This exact pending invite remains usable on the original provider,
    // not the newly disabled current selection.
    let second = assert_forwarded_bound_token(
        &state,
        &store,
        &bob,
        &alice,
        jingle_iq(
            &bob,
            alice.clone().into(),
            "incumbent",
            Action::SessionAccept,
            None,
        ),
        &original,
        SHARED_PROVIDER,
    )
    .await;
    assert_eq!(second, first);
    assert!(Arc::ptr_eq(
        &manager
            .router()
            .bound_sfu(&original, first)
            .expect("retained provider"),
        &provider
    ));
    assert!(store
        .binding(first)
        .await
        .expect("binding")
        .expect("persisted")
        .end
        .is_none());
}

async fn join_and_unlock_room(
    state: &WebSocketState,
    connection: &mut DurableCallTestConnection,
    occupant: &FullJid,
    room: &jid::BareJid,
) {
    use waddle_xmpp::muc::presence::NS_MUC;
    use waddle_xmpp::muc::room_actor::GetSnapshot;
    use waddle_xmpp::muc::room_registry_actor::GetRoom;
    use waddle_xmpp::muc::NS_MUC_OWNER;
    use waddle_xmpp::xep::xep0004::NS_DATA_FORMS;

    let join = Element::builder("presence", waddle_xmpp::ns::JABBER_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{room}/alice"),
        )
        .append(Element::builder("x", NS_MUC).build())
        .build();
    let frames = connection.dispatch(join).await;
    assert!(
        frames.iter().all(|frame| !frame
            .parse::<Element>()
            .is_ok_and(|element| element.attr("type") == Some("error"))),
        "occupant join failed: {frames:?}"
    );
    // Submit the empty XEP-0045 owner form to unlock an instant room.
    let form = Element::builder("x", NS_DATA_FORMS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .build();
    let iq = Iq::Set {
        from: None,
        to: Some(room.clone().into()),
        id: format!("unlock-{}", room.node().expect("room node")),
        payload: Element::builder("query", NS_MUC_OWNER).append(form).build(),
    };
    let frames = connection.dispatch(iq.into()).await;
    assert!(
        frames.iter().any(|frame| frame
            .parse::<Element>()
            .is_ok_and(|element| element.attr("type") == Some("result"))),
        "instant room unlock failed: {frames:?}"
    );
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("room lookup")
        .expect("created room");
    let snapshot = actor.ask(GetSnapshot).await.expect("room snapshot");
    assert!(
        snapshot.room.session_generation(occupant).is_some(),
        "refusal needs a genuinely seated MUC occupant"
    );
}

#[tokio::test]
async fn occupied_muji_policy_and_rate_refusals_do_not_prepare_or_bind_provider() {
    use waddle_xmpp::protocol::handlers::session_initiate_rate_limit::DEFAULT_MAX_INITIATES;

    let (descriptor, provider, admin) = provider();
    let (state, binding_database, manager) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        None,
    )
    .await;
    seed_local_account(&state, "alice").await;
    make_deployment_owner(&state, "alice").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let mut connection = DurableCallTestConnection::bind(Arc::clone(&state), alice.clone()).await;
    let control_room: jid::BareJid = "binding-control@muc.example.com"
        .parse()
        .expect("control room");
    let denied_room: jid::BareJid = "binding-denied@muc.example.com"
        .parse()
        .expect("denied room");
    join_and_unlock_room(&state, &mut connection, &alice, &control_room).await;
    join_and_unlock_room(&state, &mut connection, &alice, &denied_room).await;
    let mixer: jid::Jid = "calls.example.com".parse().expect("mixer");
    let control_call = CallId::try_new(control_room.as_str()).expect("control call");
    let denied_call = CallId::try_new(denied_room.as_str()).expect("denied call");
    let alice_identity = Identity::from_jid(alice.clone());

    // Positive control: an occupied, authorized initiate traverses the
    // concrete provider preparation and registers with a durable binding.
    let admitted = connection
        .dispatch(
            jingle_iq(
                &alice,
                mixer.clone(),
                "control-admitted",
                Action::SessionInitiate,
                Some(control_room.as_str()),
            )
            .into(),
        )
        .await;
    assert!(
        admitted
            .iter()
            .any(|frame| frame.contains("session-accept") && frame.contains("<token")),
        "control must issue Muji credentials: {admitted:?}"
    );
    let store = CallBindingStore::new(binding_database.clone());
    let binding = store
        .active_binding(&control_call)
        .await
        .expect("lookup")
        .expect("admitted Muji call");
    // The actual issued credential must identify the seated occupancy,
    // not an unrelated connection/session generation.
    let token = admitted
        .iter()
        .filter_map(|frame| frame.parse::<Element>().ok())
        .find_map(|frame| {
            frame
                .children()
                .find(|child| child.name() == "jingle")
                .and_then(|jingle| jingle.children().find(|child| child.name() == "content"))
                .and_then(|content| content.children().find(|child| child.name() == "transport"))
                .and_then(|transport| transport.children().find(|child| child.name() == "token"))
                .map(Element::text)
        })
        .expect("published Muji token");
    #[derive(serde::Deserialize)]
    struct Claims {
        attributes: ParticipantAttributes,
    }
    let claims = jsonwebtoken::decode::<Claims>(
        &token,
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    )
    .expect("verify issued Muji token")
    .claims;
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(waddle_xmpp::muc::room_registry_actor::GetRoom {
            room_jid: control_room.clone(),
        })
        .await
        .expect("room lookup")
        .expect("room actor");
    let snapshot = actor
        .ask(waddle_xmpp::muc::room_actor::GetSnapshot)
        .await
        .expect("snapshot");
    let generation = snapshot
        .room
        .session_generation(&alice)
        .expect("current seated generation");
    assert_eq!(claims.attributes.binding_id, Some(binding.id));
    assert_eq!(claims.attributes.media_generation, Some(generation));
    let occupant = RoomOccupant {
        room: control_room.clone(),
        occupant_id: waddle_xmpp::xep::xep0421::generate_occupant_id(
            &alice.to_bare(),
            &control_room,
            &state.deps.occupant_id_secret,
        ),
    };
    assert_started(&binding_database, &binding, member(&alice, Some(occupant))).await;
    assert_eq!(
        audit_records(&binding_database, &control_call).await.len(),
        1
    );
    assert!(provider
        .service
        .has_call_participant(&control_call, &alice_identity));
    let counts_before_denials = admin.counts();
    assert!(
        counts_before_denials[1] > 0 && counts_before_denials[2] > 0,
        "positive control must actually probe provider"
    );

    reload_tenants(&state, &[manifest(false)]);
    manager.refresh().await.expect("disable calls");
    // These valid, occupied requests hit the policy gate after consuming the
    // initiate budget, but before constructing any binding or provider work.
    for n in 1..DEFAULT_MAX_INITIATES {
        let sid = format!("policy-denied-{n}");
        let frames = connection
            .dispatch(
                jingle_iq(
                    &alice,
                    mixer.clone(),
                    &sid,
                    Action::SessionInitiate,
                    Some(denied_room.as_str()),
                )
                .into(),
            )
            .await;
        assert_rejected(&frames);
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("calls are not available on this server")),
            "must reach tenant policy denial, not the occupancy gate: {frames:?}"
        );
        assert_never_bound(&binding_database, &denied_call).await;
        assert!(audit_records(&binding_database, &denied_call)
            .await
            .is_empty());
        assert_eq!(admin.counts(), counts_before_denials);
        assert!(!provider
            .service
            .has_call_participant(&denied_call, &alice_identity));
    }
    reload_tenants(&state, &[manifest(true)]);
    manager.refresh().await.expect("enable calls");
    let frames = connection
        .dispatch(
            jingle_iq(
                &alice,
                mixer,
                "rate-denied",
                Action::SessionInitiate,
                Some(denied_room.as_str()),
            )
            .into(),
        )
        .await;
    assert_rejected(&frames);
    assert!(
        frames
            .iter()
            .any(|frame| frame.contains("session-initiate rate limit exceeded")),
        "must hit the exhausted initiate rate budget: {frames:?}"
    );
    assert_never_bound(&binding_database, &denied_call).await;
    assert_eq!(
        admin.counts(),
        counts_before_denials,
        "no SFU list/lookup/occupancy attempts on denied Muji"
    );
    assert!(!provider
        .service
        .has_call_participant(&denied_call, &alice_identity));
}

#[tokio::test]
async fn prior_terminal_sweep_finishes_before_next_muji_advertisement_not_jingle() {
    use waddle_server::call_binding::BindingEndReason;
    use waddle_xmpp::muc::room_actor::GetSnapshot;
    use waddle_xmpp::muc::room_registry_actor::GetRoom;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::MujiContent;

    let (descriptor, provider, _) = provider();
    let (state, database, manager) =
        websocket_state_with_durable_calls(descriptor, provider, &manifest(true), None).await;
    seed_local_account(&state, "alice").await;
    make_deployment_owner(&state, "alice").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let room: jid::BareJid = "terminal-before-presence@muc.example.com"
        .parse()
        .expect("room");
    let call = CallId::try_new(room.as_str()).expect("call");
    let mut connection = DurableCallTestConnection::bind(Arc::clone(&state), alice.clone()).await;
    join_and_unlock_room(&state, &mut connection, &alice, &room).await;
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("registry")
        .expect("room actor");
    let muji_presence = |muji: Muji| {
        Element::builder("presence", waddle_xmpp::ns::JABBER_CLIENT)
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                format!("{room}/alice"),
            )
            .append(muji.to_element())
            .build()
    };
    let contents = || {
        Muji::with_contents(vec![MujiContent::new(
            "audio",
            waddle_xmpp::xep::xep0272::Creator::Initiator,
            MediaKind::Audio,
        )])
    };
    let thread_id = || {
        state
            .deps
            .protocol
            .call_threads
            .get(&room)
            .map(|entry| entry.thread_id.clone())
    };
    let livekit_has_alice_in = |binding: &CallBinding| {
        let mut evidence = waddle_sfu::ObservedCallSids::new(
            Some(waddle_sfu::RoomSid::try_new("RM_advertised").expect("room SID")),
            Some(waddle_sfu::ParticipantSid::try_new("PA_advertised").expect("participant SID")),
        );
        evidence.binding_id = Some(binding.id);
        assert_eq!(
            manager.router().register_call_participant_observed(
                &call,
                &Identity::from_jid(alice.clone()),
                &evidence,
            ),
            waddle_sfu::SidObservationDisposition::Applied
        );
    };
    let previous = manager.admit(&call, true).await.expect("previous call");
    livekit_has_alice_in(&previous);
    // Model its previously published advertisement/thread, then terminalize
    // the binding without delivering the queued actor cleanup yet.
    let old_frames = connection.dispatch(muji_presence(contents())).await;
    assert!(
        old_frames
            .iter()
            .any(|frame| frame.contains("<muji") && !frame.contains("type=\"error\"")),
        "old Muji echo: {old_frames:?}"
    );
    let old_thread = thread_id().expect("old active thread");
    assert!(manager
        .end_confirmed(&previous, BindingEndReason::Completed)
        .await
        .expect("end prior binding"));
    assert!(
        manager.admit(&call, true).await.is_err(),
        "terminal cleanup remains owed"
    );

    // Exercise XEP-0272's production sequence: preparing echo, Step 2
    // content presence, then Step 3 Jingle. The previous thread must finish
    // before the first fresh advertisement is accepted.
    let preparing = connection.dispatch(muji_presence(Muji::preparing())).await;
    assert!(
        preparing
            .iter()
            .any(|frame| frame.contains("preparing") && !frame.contains("type=\"error\"")),
        "preparing echo: {preparing:?}"
    );
    assert!(
        thread_id().is_none(),
        "old active thread must be finished before preparation"
    );
    let step_two = connection.dispatch(muji_presence(contents())).await;
    assert!(
        step_two
            .iter()
            .any(|frame| frame.contains("<muji") && !frame.contains("type=\"error\"")),
        "Step 2 echo: {step_two:?}"
    );
    assert!(thread_id().is_none(), "nobody is in the fresh call yet");
    let mixer: jid::Jid = "calls.example.com".parse().expect("mixer");
    let initiate = |sid: &str| {
        jingle_iq(
            &alice,
            mixer.clone(),
            sid,
            Action::SessionInitiate,
            Some(room.as_str()),
        )
        .into()
    };
    let accepted = connection.dispatch(initiate("successor-step-three")).await;
    assert!(
        accepted
            .iter()
            .any(|frame| frame.contains("session-accept") && frame.contains("<token")),
        "Step 3 credentials: {accepted:?}"
    );
    let successor = CallBindingStore::new(database)
        .active_binding(&call)
        .await
        .expect("binding lookup")
        .expect("successor binding");
    assert_ne!(previous.id, successor.id);
    let snapshot = actor.ask(GetSnapshot).await.expect("room snapshot");
    assert!(
        snapshot
            .room
            .muji_for_session("alice", &alice)
            .is_some_and(|muji| muji.is_active()),
        "Step 3 must preserve the Step 2 advertisement"
    );
    livekit_has_alice_in(&successor);
    connection.dispatch(muji_presence(contents())).await;
    let new_thread = thread_id().expect("fresh active thread");
    assert_ne!(new_thread, old_thread);

    // If a terminal transition races after an allowed Step 2 and before
    // Step 3, the client must restart preparation rather than receiving a
    // token for an advertisement that a Jingle-triggered sweep erased.
    assert!(manager
        .end_confirmed(&successor, BindingEndReason::Completed)
        .await
        .expect("terminal race"));
    let rejected = connection
        .dispatch(initiate("terminal-after-step-two"))
        .await;
    assert_rejected(&rejected);
    assert!(
        manager.admit(&call, true).await.is_err(),
        "Jingle must not consume the terminal sweep"
    );
    assert_eq!(thread_id(), Some(new_thread));
    assert!(actor
        .ask(GetSnapshot)
        .await
        .expect("snapshot")
        .room
        .muji_for_session("alice", &alice)
        .is_some());

    // A delayed background sweep may settle before the rejected client
    // retries its next IQ. The pending-row check alone is insufficient once
    // its row is done: a successor requires a fresh active advertisement.
    waddle_server::test_support::drain_terminal_muji_at_admission(&state, &call)
        .await
        .expect("terminal cleanup settled");
    assert!(thread_id().is_none());
    let rejected_without_presence = connection
        .dispatch(initiate("retry-without-step-two"))
        .await;
    assert_rejected(&rejected_without_presence);
    assert!(
        manager
            .resolve_existing(&call)
            .await
            .expect("lookup")
            .is_none(),
        "no successor without fresh active Muji"
    );
}
