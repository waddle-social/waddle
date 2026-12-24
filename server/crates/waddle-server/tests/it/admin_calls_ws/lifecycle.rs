use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jid::{BareJid, FullJid};
use minidom::rxml::xml_ncname;
use minidom::Element;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use waddle_server::audit_trail::{
    AuditActor, AuditService, AuditTrailStore, CallAuditEvent, CallEndReason,
    ParticipantLeaveReason, ParticipantObservation,
};
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::call_binding::{CallBindingStore, ProviderDescriptor};
use waddle_server::call_binding_authority::CallBindingAuthority;
use waddle_server::call_binding_runtime::CallBindingManager;
use waddle_server::call_teardown_outbox::CallTeardownOutboxStore;
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::config::MultiTenantConfig;
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::{TenantManifestSpec, TenantSfuSpec};
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    accept_call_participant_observation, account_db, publish_authorized_call_participant, router,
    spawn_durable_call_maintenance, websocket_state_with_durable_calls_across_tenants,
    WebSocketState,
};
use waddle_server::test_support::{drain_bound_call_teardown_at, make_deployment_owner};
use waddle_sfu::{
    AdminCallSite, ApiKey, ApiSecret, CallId, Identity, ListedRoom, ListedRoomName, LiveKitAdmin,
    LiveKitSfu, MediaCapabilities, ObservedCallSids, ParticipantSid, RoomOccupancy, RoomSid,
    SfuConfig, SfuError, TenantSfu, TurnHost, TurnSharedSecret, WebsocketUrl,
};
use waddle_sfu::{DedicatedSfus, SfuRouter};
use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_ws_test_support::iq::{bound_jid, round_trip, send_stanza, unlock_created_room};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::call_fields;
use waddle_xmpp::admin::{
    NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_END, NS_ADMIN_CALLS_END_ALL,
    NS_ADMIN_CALLS_LIST,
};
use waddle_xmpp::disco::DISCO_ITEMS_NS;
use waddle_xmpp::muc::admin::NS_MUC_ADMIN;
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::ns::{JABBER_CLIENT, STANZAS};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, NS_DATA_FORMS};
use waddle_xmpp::xep::xep0050::{Action, Command, NS_COMMANDS};
use waddle_xmpp::xep::xep0334::{has_hint, Hint};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    NoticeCode, NoticeValueName, NS_WADDLE_CALL_NOTICE,
};
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Lang, Message, MessageType};

use super::{discover, execute, run_command};

#[path = "room_end.rs"]
mod room_end;

#[path = "audit.rs"]
mod audit;

#[path = "operators.rs"]
mod operators;

const DOMAIN: &str = "example.com";
const PASSWORD: &str = "owner-call-command-password";

const WAIT: Duration = Duration::from_secs(15);
const SHARED_ENDPOINT: &str = "wss://shared.owner-fixture.example/";

type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SfuError>> + Send + 'a>>;
type AfterDelete = Box<dyn FnOnce() -> AdminFuture<'static, ()> + Send>;

#[derive(Default)]
struct RecordingAdmin {
    rooms: Mutex<HashSet<CallId>>,
    deletes: Mutex<Vec<(CallId, AdminCallSite)>>,
    after_delete: Mutex<Option<AfterDelete>>,
}

impl LiveKitAdmin for RecordingAdmin {
    fn list_rooms(&self, _: AdminCallSite) -> AdminFuture<'_, Vec<ListedRoom>> {
        Box::pin(async {
            Ok(self
                .rooms
                .lock()
                .expect("provider rooms")
                .iter()
                .map(|call| ListedRoom {
                    name: ListedRoomName::Waddle(call.clone()),
                    sid: Some(RoomSid::try_new("RM_owner_fixture").expect("room SID")),
                    num_participants: Some(1),
                })
                .collect())
        })
    }

    fn remove_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn delete_room<'a>(&'a self, site: AdminCallSite, call: &'a CallId) -> AdminFuture<'a, ()> {
        Box::pin(async move {
            self.deletes
                .lock()
                .expect("provider deletes")
                .push((call.clone(), site));
            self.rooms.lock().expect("provider rooms").remove(call);
            let after_delete = self.after_delete.lock().expect("delete hook").take();
            if let Some(after_delete) = after_delete {
                after_delete().await?;
            }
            Ok(())
        })
    }

    fn update_participant<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: MediaCapabilities,
    ) -> AdminFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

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
        _: AdminCallSite,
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

fn provider(endpoint: &str, admin: Arc<RecordingAdmin>) -> (ProviderDescriptor, Arc<TenantSfu>) {
    let secret =
        ApiSecret::from_text("fixture-secret-does-not-leave-the-test").expect("API secret");
    let config = SfuConfig {
        api_key: ApiKey::new("owner-fixture-key"),
        api_secret: secret.clone(),
        webhook_api_key: None,
        webhook_secret: secret,
        ws_url: WebsocketUrl::try_new(endpoint.parse().expect("URL")).expect("endpoint"),
        turn_host: TurnHost::new("turn.example.com"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("owner-fixture-turn"),
        token_ttl: chrono::Duration::seconds(60),
        turn_ttl: chrono::Duration::seconds(60),
    };
    let descriptor = ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key)
        .expect("provider descriptor");
    let sfu = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        config, admin,
    ))));
    (descriptor, sfu)
}

struct Fixture {
    state: Arc<WebSocketState>,
    db: Database,
    manager: Arc<CallBindingManager>,
    url: String,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start(
        db: Database,
        admin: Arc<RecordingAdmin>,
        others: &[(TenantManifestSpec, Database)],
    ) -> Self {
        Self::with_deployment(db, admin, others, MultiTenantConfig::default()).await
    }

    async fn with_deployment(
        db: Database,
        admin: Arc<RecordingAdmin>,
        others: &[(TenantManifestSpec, Database)],
        deployment: MultiTenantConfig,
    ) -> Self {
        let (descriptor, sfu) = provider(SHARED_ENDPOINT, admin);
        let manifest = serde_json::from_value(json!({
            "tenantId": DOMAIN, "hostnames": [DOMAIN], "admins": ["owner@example.com"],
            "calls": {"enabled": true, "maxConcurrentRooms": 5, "maxConcurrentRecordings": 0, "defaultLanguage": "nb-NO"}
        }))
        .expect("manifest");
        let (state, db, manager) = websocket_state_with_durable_calls_across_tenants(
            descriptor,
            sfu,
            &manifest,
            deployment,
            db,
            Duration::from_secs(60),
            others,
        )
        .await;
        state.deps.app_state.node_lifecycle.serve();
        let app = router(Arc::clone(&state)).layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state.deps.app_state.tenant_resolver),
            resolve_tenant_host,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve WebSockets");
        });
        Self {
            state,
            db,
            manager,
            url: format!("ws://{address}/ws"),
            server,
        }
    }

    async fn register(&self, domain: &str, localpart: &str) {
        let jid: BareJid = format!("{localpart}@{domain}")
            .parse()
            .expect("account JID");
        let db = account_db(&self.state, &jid);
        NativeUserStore::new(db.global_actor().clone())
            .register(RegisterRequest {
                username: localpart.to_owned(),
                domain: domain.to_owned(),
                password: PASSWORD.to_owned(),
                email: None,
            })
            .await
            .expect("register local account");
    }

    async fn connect(&self, domain: &str, localpart: &str) -> WsXmppClient {
        WsXmppClient::connect_and_auth_with_host(
            &self.url, domain, domain, localpart, PASSWORD, "web",
        )
        .await
        .expect("authenticate and bind")
    }
}

async fn reopen(path: &Path) -> Database {
    let options = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    Database::from_tenant_db(
        "owner-call-fixture",
        TenantDb::open(path, options)
            .await
            .expect("open tenant file"),
    )
}

fn successful_command(iq: &Element, status: &str) -> Element {
    assert_eq!(iq.attr("type"), Some("result"), "{iq:?}");
    let command = iq
        .get_child("command", NS_COMMANDS)
        .expect("command payload");
    assert_eq!(command.attr("status"), Some(status), "{command:?}");
    command.clone()
}

fn selected_field(container: &Element, name: &str) -> Element {
    container
        .children()
        .find(|field| field.attr("var") == Some(name))
        .expect("field")
        .clone()
}

fn value(container: &Element, name: &str) -> String {
    selected_field(container, name)
        .get_child("value", NS_DATA_FORMS)
        .expect("field value")
        .text()
}

async fn submit(
    client: &mut WsXmppClient,
    domain: &str,
    node: &str,
    session: &str,
    field: Field,
) -> Element {
    let command = Command::new(node)
        .with_action(Action::Complete)
        .with_session_id(session)
        .with_form(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(node))
                .add_field(field),
        );
    run_command(client, domain, command).await
}

async fn owner_audits(db: &Database) -> Vec<(String, Value)> {
    let conn = db.guard().await.expect("audit connection");
    let mut rows = conn.query("SELECT event_type, payload_json FROM audit_records WHERE event_type LIKE 'owner_call%' ORDER BY event_type", ()).await.expect("owner audit query");
    let mut events = Vec::new();
    while let Some(row) = rows.next().await.expect("audit row") {
        events.push((
            row.get(0).expect("event type"),
            serde_json::from_str(&row.get::<String>(1).expect("payload")).expect("JSON payload"),
        ));
    }
    events
}

#[tokio::test]
async fn owner_end_audits_each_command_stage() {
    let db = Database::in_memory("owner-stages")
        .await
        .expect("tenant DB");
    let fixture = Fixture::start(db, Arc::new(RecordingAdmin::default()), &[]).await;
    fixture.register(DOMAIN, "owner").await;
    let mut owner = fixture.connect(DOMAIN, "owner").await;

    let empty = execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END).await;
    successful_command(&empty, "completed");
    let events = owner_audits(&fixture.db).await;
    assert_eq!(events.len(), 1, "one audit for the empty end prompt");
    assert_eq!(events[0].0, "owner_call_end_prompted");
    assert_eq!(events[0].1["live_count"], 0);

    let call = CallId::try_new("stages@muc.example.com").expect("room call");
    let binding = fixture
        .manager
        .admit(&call, true)
        .await
        .expect("live binding");
    let prompt = successful_command(
        &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END).await,
        "executing",
    );
    assert_eq!(owner_audits(&fixture.db).await.len(), 2);
    let session = prompt.attr("sessionid").expect("end session");
    let invalid = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END,
        session,
        Field::text_single(call_fields::BINDING_ID, "invalid"),
    )
    .await;
    assert_error(&invalid, "bad-request", STANZAS);
    assert_eq!(owner_audits(&fixture.db).await.len(), 3);
    let valid = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END,
        session,
        Field::text_single(call_fields::BINDING_ID, binding.id.to_string()),
    )
    .await;
    successful_command(&valid, "completed");
    assert_eq!(owner_audits(&fixture.db).await.len(), 4);

    let prompt = successful_command(
        &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END_ALL).await,
        "executing",
    );
    assert_eq!(owner_audits(&fixture.db).await.len(), 5);
    let session = prompt.attr("sessionid").expect("end-all session");
    let declined = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END_ALL,
        session,
        Field::boolean(call_fields::CONFIRM, false),
    )
    .await;
    assert_error(&declined, "bad-request", STANZAS);
    let events = owner_audits(&fixture.db).await;
    assert_eq!(events.len(), 6);
    assert!(events
        .iter()
        .all(|(_, payload)| payload["actor"]["tenant_owner"]["account"] == "owner@example.com"));
    assert_eq!(
        events
            .iter()
            .filter(|(_, payload)| payload["result"] == "refused")
            .count(),
        2
    );
    let confirmed = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END_ALL,
        session,
        Field::boolean(call_fields::CONFIRM, true),
    )
    .await;
    successful_command(&confirmed, "completed");
    let events = owner_audits(&fixture.db).await;
    assert_eq!(events.len(), 7);
    assert!(events.iter().any(|(kind, payload)| {
        kind == "owner_calls_end_all_requested"
            && payload["result"] == "succeeded"
            && payload["actor"]["tenant_owner"]["account"] == "owner@example.com"
    }));

    let conn = fixture.db.guard().await.expect("audit connection");
    let mut rows = conn.query(
        "SELECT room_jid, call_id, binding_id FROM audit_records WHERE event_type = 'owner_call_end_requested' AND binding_id = ?",
        [binding.id.to_string()],
    ).await.expect("query indexed command audit");
    let row = rows
        .next()
        .await
        .expect("audit query result")
        .expect("indexed audit");
    assert_eq!(
        row.get::<String>(0).expect("room"),
        "stages@muc.example.com"
    );
    assert_eq!(row.get::<String>(1).expect("call ID"), call.to_string());
    assert_eq!(
        row.get::<String>(2).expect("binding ID"),
        binding.id.to_string()
    );
}

async fn assert_notice(
    client: &mut WsXmppClient,
    from: &str,
    kind: MessageType,
    values: &[(NoticeValueName, &str)],
) {
    let frame = client
        .recv_matching_within(WAIT, |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.get_child("notice", NS_WADDLE_CALL_NOTICE).is_some())
        })
        .await
        .expect("readable owner-end notice");
    let message =
        Message::try_from(frame.parse::<Element>().expect("notice XML")).expect("message");
    assert_eq!(message.from, Some(from.parse().expect("sender")));
    assert_eq!(message.to, Some(bound_jid(client)));
    assert_eq!(message.type_, kind);
    assert!(has_hint(&message, Hint::NoStore));
    assert_eq!(
        has_hint(&message, Hint::NoCopy),
        kind == MessageType::Normal
    );
    assert_eq!(
        message.bodies.get(&Lang::from("en")).map(String::as_str),
        Some("The tenant owner ended this call."),
    );
    let notice = message
        .payloads
        .iter()
        .find(|child| child.name() == "notice")
        .expect("structured notice");
    assert_eq!(notice.ns().as_str(), NS_WADDLE_CALL_NOTICE);
    assert_eq!(
        notice.attr("code"),
        Some(NoticeCode::call_ended_by_owner().as_str())
    );
    assert_eq!(notice.children().count(), values.len());
    for (name, expected) in values {
        let value = notice
            .children()
            .find(|child| {
                child.is("value", NS_WADDLE_CALL_NOTICE)
                    && child.attr("name") == Some(name.as_str())
            })
            .expect("notice value");
        assert_eq!(value.text(), *expected);
    }
}

#[tokio::test]
async fn owner_end_audits_cancel_and_bad_action() {
    let db = Database::in_memory("owner-actions")
        .await
        .expect("tenant DB");
    let fixture = Fixture::start(db, Arc::new(RecordingAdmin::default()), &[]).await;
    fixture.register(DOMAIN, "owner").await;
    let mut owner = fixture.connect(DOMAIN, "owner").await;

    for (action, result) in [(Action::Next, "refused"), (Action::Cancel, "succeeded")] {
        let prompt = successful_command(
            &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END_ALL).await,
            "executing",
        );
        let session = prompt.attr("sessionid").expect("end-all session");
        let before = owner_audits(&fixture.db).await.len();
        let reply = run_command(
            &mut owner,
            DOMAIN,
            Command::new(NS_ADMIN_CALLS_END_ALL)
                .with_action(action)
                .with_session_id(session),
        )
        .await;
        match action {
            Action::Cancel => {
                successful_command(&reply, "canceled");
            }
            _ => assert_error(&reply, "bad-action", NS_COMMANDS),
        }
        let events = owner_audits(&fixture.db).await;
        assert_eq!(events.len(), before + 1, "one audit for {action}");
        assert_eq!(
            events
                .iter()
                .filter(|(kind, payload)| {
                    kind == "owner_call_command_action"
                        && payload["action"] == action.as_str()
                        && payload["result"] == result
                        && payload["actor"]["tenant_owner"]["account"] == "owner@example.com"
                })
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn owner_ends_a_shared_direct_call_after_restart() {
    let directory = tempfile::tempdir().expect("tenant directory");
    let path = directory.path().join("tenant.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("tenant schema");
    let admin = Arc::new(RecordingAdmin::default());
    let call = CallId::try_new("alice@example.com::owner-end-fixture").expect("direct call");
    let binding_id = {
        let fixture = Fixture::start(reopen(&path).await, Arc::clone(&admin), &[]).await;
        for who in ["owner", "alice", "bob", "carol"] {
            fixture.register(DOMAIN, who).await;
        }
        let mut owner = fixture.connect(DOMAIN, "owner").await;
        let alice = Identity::from_jid(
            "alice@example.com/web"
                .parse::<FullJid>()
                .expect("Alice device"),
        );
        let bob = Identity::from_jid(
            "bob@example.com/web"
                .parse::<FullJid>()
                .expect("Bob device"),
        );
        let generation = OccupancySessionGeneration::mint();
        let binding =
            publish_authorized_call_participant(&fixture.state, &call, &alice, generation).await;
        let other = publish_authorized_call_participant(
            &fixture.state,
            &call,
            &bob,
            OccupancySessionGeneration::mint(),
        )
        .await;
        assert_eq!(binding.id, other.id);
        let carol = Identity::from_jid("carol@example.com/web".parse().expect("Carol device"));
        assert_eq!(
            publish_authorized_call_participant(
                &fixture.state,
                &call,
                &carol,
                OccupancySessionGeneration::mint(),
            )
            .await
            .id,
            binding.id,
        );
        let room_sid = RoomSid::try_new("RM_owner_fixture").expect("room SID");
        for (identity, sid) in [(&alice, "PA_alice"), (&bob, "PA_bob"), (&carol, "PA_carol")] {
            let mut evidence = ObservedCallSids::new(
                Some(room_sid.clone()),
                Some(ParticipantSid::try_new(sid).expect("participant SID")),
            );
            evidence.binding_id = Some(binding.id);
            assert_eq!(
                accept_call_participant_observation(
                    &fixture.state,
                    &binding,
                    identity,
                    &evidence,
                    None
                )
                .await,
                ParticipantObservation::Applied,
            );
            if identity == &carol {
                assert_eq!(
                    accept_call_participant_observation(
                        &fixture.state,
                        &binding,
                        identity,
                        &evidence,
                        Some(ParticipantLeaveReason::Left),
                    )
                    .await,
                    ParticipantObservation::Applied,
                );
            }
        }
        // A token can be issued without the device joining.
        let unjoined =
            Identity::from_jid("carol@example.com/other".parse().expect("unjoined device"));
        assert_eq!(
            publish_authorized_call_participant(
                &fixture.state,
                &call,
                &unjoined,
                OccupancySessionGeneration::mint(),
            )
            .await
            .id,
            binding.id,
        );
        admin
            .rooms
            .lock()
            .expect("provider rooms")
            .insert(call.clone());

        let list = successful_command(
            &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_LIST).await,
            "completed",
        );
        let form = list.get_child("x", NS_DATA_FORMS).expect("result form");
        assert!(form.get_child("reported", NS_DATA_FORMS).is_some());
        assert!(form.get_child("field", NS_DATA_FORMS).is_none());
        let row = form.get_child("item", NS_DATA_FORMS).expect("live call");
        assert_eq!(value(row, call_fields::BINDING_ID), binding.id.to_string());
        assert_eq!(value(row, call_fields::KIND), "direct");
        assert_eq!(value(row, call_fields::ROOM), "");
        assert_eq!(value(row, call_fields::SFU_KIND), "shared");
        assert_eq!(
            value(row, call_fields::SFU_ID),
            binding.provider_id.to_string()
        );
        assert_eq!(value(row, call_fields::PARTICIPANT_COUNT), "2");
        assert_eq!(
            chrono::DateTime::parse_from_rfc3339(&value(row, call_fields::STARTED_AT))
                .expect("UTC date")
                .timestamp_millis(),
            binding.started_at_ms,
        );
        for quota in [
            "Rooms: 1 / 5",
            "Recordings: 0 / 0",
            "Captioned calls: 0 / unlimited",
        ] {
            assert!(list
                .children()
                .any(|child| child.name() == "note" && child.text() == quota));
        }

        let prompt = successful_command(
            &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END).await,
            "executing",
        );
        let choice = selected_field(
            prompt.get_child("x", NS_DATA_FORMS).expect("end form"),
            call_fields::BINDING_ID,
        );
        assert_eq!(choice.attr("type"), Some("list-single"));
        assert!(choice.get_child("required", NS_DATA_FORMS).is_some());
        assert_eq!(
            choice
                .get_child("option", NS_DATA_FORMS)
                .expect("call choice")
                .get_child("value", NS_DATA_FORMS)
                .expect("choice value")
                .text(),
            binding.id.to_string(),
        );
        let result = submit(
            &mut owner,
            DOMAIN,
            NS_ADMIN_CALLS_END,
            prompt.attr("sessionid").expect("end session"),
            Field::text_single(call_fields::BINDING_ID, binding.id.to_string()),
        )
        .await;
        assert!(successful_command(&result, "completed")
            .get_child("x", NS_DATA_FORMS)
            .is_none());
        assert!(admin.deletes.lock().expect("provider deletes").is_empty());
        let owner_audits = owner_audits(&fixture.db).await;
        assert_eq!(
            owner_audits
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "owner_call_end_prompted",
                "owner_call_end_requested",
                "owner_calls_listed"
            ],
        );
        assert!(
            owner_audits
                .iter()
                .all(|(_, payload)| payload["actor"]["tenant_owner"]["account"]
                    == "owner@example.com")
        );
        owner.close().await.expect("close owner session");
        let db = fixture.db.clone();
        drop(fixture);
        db.close().await.expect("release first database owner");
        binding.id
    };

    let fixture = Fixture::start(reopen(&path).await, Arc::clone(&admin), &[]).await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    let mut bob = fixture.connect(DOMAIN, "bob").await;
    let mut carol = fixture.connect(DOMAIN, "carol").await;
    let mut unjoined = WsXmppClient::connect_and_auth_with_host(
        &fixture.url,
        DOMAIN,
        DOMAIN,
        "carol",
        PASSWORD,
        "other",
    )
    .await
    .expect("connect unjoined device");
    let _stop = spawn_durable_call_maintenance(&fixture.state, &fixture.manager).drop_guard();
    let values = [
        (NoticeValueName::initiator(), "alice@example.com"),
        (NoticeValueName::sid(), "owner-end-fixture"),
    ];
    tokio::join!(
        assert_notice(&mut alice, DOMAIN, MessageType::Normal, &values),
        assert_notice(&mut bob, DOMAIN, MessageType::Normal, &values),
    );
    for client in [&mut carol, &mut unjoined] {
        let notice = client
            .recv_matching_within(Duration::from_millis(350), |frame| {
                frame.parse::<Element>().is_ok_and(|element| {
                    element.get_child("notice", NS_WADDLE_CALL_NOTICE).is_some()
                })
            })
            .await;
        let error = notice.expect_err("device outside the call received a notice");
        assert!(error.starts_with("Timeout waiting for"), "{error}");
    }
    let deletes = admin.deletes.lock().expect("provider deletes").clone();
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].0, call);
    assert_eq!(deletes[0].1.subject(), "waddle:owner-end-call");
    let binding = CallBindingStore::new(fixture.db.clone())
        .binding(binding_id)
        .await
        .expect("binding read")
        .expect("known binding");
    assert_eq!(
        binding.end.expect("committed end").reason.as_str(),
        "tenant_owner"
    );
    let events = AuditTrailStore::new(fixture.db.clone())
        .read_call_lifecycle(20)
        .await
        .expect("lifecycle");
    assert!(events.iter().any(|record| record.binding_id() == Some(binding_id) && matches!(
        record.event(),
        CallAuditEvent::Ended { reason: CallEndReason::TenantOwner, actor: AuditActor::TenantOwner(actor), .. }
            if actor.account.to_string() == "owner@example.com"
    )));
}

#[tokio::test]
async fn owner_end_notifies_device_that_leaves_during_delete() {
    assert_owner_end_notifies_departed_device(false).await;
}

#[tokio::test]
async fn owner_end_retry_notifies_device_that_left_during_first_delete() {
    assert_owner_end_notifies_departed_device(true).await;
}

async fn assert_owner_end_notifies_departed_device(retry: bool) {
    let admin = Arc::new(RecordingAdmin::default());
    let db = Database::in_memory("owner-end-departure")
        .await
        .expect("tenant DB");
    let fixture = Fixture::start(db, Arc::clone(&admin), &[]).await;
    for account in ["owner", "alice", "bob"] {
        fixture.register(DOMAIN, account).await;
    }
    let mut owner = fixture.connect(DOMAIN, "owner").await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    let mut bob = fixture.connect(DOMAIN, "bob").await;
    let call = CallId::try_new("alice@example.com::owner-end-departure").expect("direct call");
    let room = RoomSid::try_new("RM_owner_fixture").expect("room SID");
    let mut departure = None;
    for (client, sid) in [(&alice, "PA_alice"), (&bob, "PA_bob")] {
        let identity =
            Identity::from_jid(FullJid::try_from(bound_jid(client)).expect("device JID"));
        let binding = publish_authorized_call_participant(
            &fixture.state,
            &call,
            &identity,
            OccupancySessionGeneration::mint(),
        )
        .await;
        let mut evidence = ObservedCallSids::new(
            Some(room.clone()),
            Some(ParticipantSid::try_new(sid).expect("participant SID")),
        );
        evidence.binding_id = Some(binding.id);
        assert_eq!(
            accept_call_participant_observation(
                &fixture.state,
                &binding,
                &identity,
                &evidence,
                None
            )
            .await,
            ParticipantObservation::Applied,
        );
        if sid == "PA_alice" {
            departure = Some((binding, identity, evidence));
        }
    }
    let (binding, identity, evidence) = departure.expect("Alice joined the call");
    admin
        .rooms
        .lock()
        .expect("provider rooms")
        .insert(call.clone());

    let prompt = successful_command(
        &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END).await,
        "executing",
    );
    let reply = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END,
        prompt.attr("sessionid").expect("end session"),
        Field::text_single(call_fields::BINDING_ID, binding.id.to_string()),
    )
    .await;
    successful_command(&reply, "completed");

    let state = Arc::clone(&fixture.state);
    let provider = Arc::downgrade(&admin);
    let provider_call = call.clone();
    *admin.after_delete.lock().expect("delete hook") = Some(Box::new(move || {
        Box::pin(async move {
            assert_eq!(
                accept_call_participant_observation(
                    &state,
                    &binding,
                    &identity,
                    &evidence,
                    Some(ParticipantLeaveReason::Left),
                )
                .await,
                ParticipantObservation::Applied,
            );
            if retry {
                // The provider still reports the room on the first confirmation.
                provider
                    .upgrade()
                    .expect("provider")
                    .rooms
                    .lock()
                    .expect("provider rooms")
                    .insert(provider_call);
            }
            Ok(())
        })
    }));

    if retry {
        let authority = fixture
            .manager
            .authorities()
            .await
            .into_iter()
            .find_map(|(tenant, authority)| (tenant.as_str() == DOMAIN).then_some(authority))
            .expect("tenant authority");
        let first = authority
            .drain_due(waddle_server::time::now_ms())
            .await
            .expect("first end attempt");
        assert_eq!((first.attempted, first.pending, first.ended), (1, 1, 0));
        assert!(admin.rooms.lock().expect("provider rooms").remove(&call));
    }

    let _stop = spawn_durable_call_maintenance(&fixture.state, &fixture.manager).drop_guard();
    let values = [
        (NoticeValueName::initiator(), "alice@example.com"),
        (NoticeValueName::sid(), "owner-end-departure"),
    ];
    assert_notice(&mut bob, DOMAIN, MessageType::Normal, &values).await;
    assert_notice(&mut alice, DOMAIN, MessageType::Normal, &values).await;
}

async fn join_room(client: &mut WsXmppClient, room: &str, nick: &str) {
    let presence = Element::builder("presence", JABBER_CLIENT)
        .attr(xml_ncname!("to").to_owned(), format!("{room}/{nick}"))
        .append(Element::builder("x", NS_MUC).build())
        .build();
    send_stanza(client, presence).await;
    let frames = client
        .recv_until(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.get_child("subject", JABBER_CLIENT).is_some()
                    || element.attr("type") == Some("error")
            })
        })
        .await
        .expect("MUC join");
    assert!(frames
        .iter()
        .all(|frame| frame.parse::<Element>().expect("join XML").attr("type") != Some("error")));
}

fn assert_error(iq: &Element, condition: &str, ns: &str) {
    assert_eq!(iq.attr("type"), Some("error"), "{iq:?}");
    assert!(
        iq.get_child("error", JABBER_CLIENT)
            .expect("IQ error")
            .get_child(condition, ns)
            .is_some(),
        "{iq:?}"
    );
}

#[tokio::test]
async fn end_all_is_tenant_scoped_and_uses_each_calls_provider() {
    const B_DOMAIN: &str = "other.example";
    const ROOM: &str = "owner-ended@muc.example.com";
    const DEDICATED_ENDPOINT: &str = "wss://dedicated.owner-fixture.example/";

    let shared = Arc::new(RecordingAdmin::default());
    let dedicated = Arc::new(RecordingAdmin::default());
    let a_db = Database::in_memory("owner-a").await.expect("tenant A DB");
    let b_db = Database::in_memory("owner-b").await.expect("tenant B DB");
    let b_manifest = serde_json::from_value(json!({
        "tenantId": B_DOMAIN, "hostnames": [B_DOMAIN],
        "admins": ["other@other.example", "owner@example.com"]
    }))
    .expect("B manifest");
    let fixture = Fixture::start(a_db, Arc::clone(&shared), &[(b_manifest, b_db.clone())]).await;
    fixture.register(DOMAIN, "owner").await;
    fixture.register(DOMAIN, "member").await;
    fixture.register(B_DOMAIN, "other").await;
    let mut owner = fixture.connect(DOMAIN, "owner").await;
    let mut member = fixture.connect(DOMAIN, "member").await;
    let mut other = fixture.connect(B_DOMAIN, "other").await;

    let a_call = CallId::try_new("owner@example.com::shared-fixture").expect("A shared call");
    let b_call = CallId::try_new("other@other.example::shared-fixture").expect("B shared call");
    let a_shared = fixture
        .manager
        .admit(&a_call, true)
        .await
        .expect("A shared binding");
    let b_shared = fixture
        .manager
        .admit(&b_call, true)
        .await
        .expect("B shared binding");
    shared
        .rooms
        .lock()
        .expect("shared rooms")
        .extend([a_call.clone(), b_call]);

    // The dedicated descriptor uses the manifest wire shape. Inject the
    // LiveKitAdmin adapter at the binding authority, as in the drain suites.
    let dedicated_spec: TenantSfuSpec = serde_json::from_value(json!({
        "wsUrl": DEDICATED_ENDPOINT, "apiKey": "owner-fixture-key",
        "apiSecretFile": "api", "turnHost": "turn.example.com", "turnSharedSecretFile": "turn"
    }))
    .expect("dedicated descriptor");
    let descriptor = ProviderDescriptor::dedicated(&dedicated_spec).expect("provider descriptor");
    let (_, shared_sfu) = provider(SHARED_ENDPOINT, Arc::clone(&shared));
    let (_, dedicated_sfu) = provider(DEDICATED_ENDPOINT, Arc::clone(&dedicated));
    let sfu_router = Arc::new(SfuRouter::new(
        Some((*shared_sfu).clone()),
        Arc::clone(&fixture.state.deps.app_state.tenant_resolver) as Arc<dyn DedicatedSfus>,
    ));
    let authority = CallBindingAuthority::new(
        fixture.db.clone(),
        sfu_router,
        DOMAIN.parse().expect("domain"),
        Some("muc.example.com".parse().expect("MUC domain")),
    );
    authority
        .recover(|_| Some(Arc::clone(&shared_sfu)))
        .await
        .expect("rehydrate shared incumbent");
    let now = waddle_server::time::now_ms();
    authority
        .select_current(Some((&descriptor, dedicated_sfu)), now, now + 60_000)
        .await
        .expect("select dedicated SFU");
    let room_call = CallId::try_new(ROOM).expect("room call");
    let room_binding = authority
        .bind_authorized_with_actor(
            &room_call,
            now,
            AdmissionRequest {
                identities: &[],
                gate: AdmissionGate::Room(AccountStanding::Moderator),
            },
            &AuditActor::Service(AuditService::SignalingCleanup),
            None,
        )
        .await
        .expect("room binding");
    dedicated
        .rooms
        .lock()
        .expect("dedicated rooms")
        .insert(room_call.clone());

    make_deployment_owner(&fixture.state, "owner").await;
    join_room(&mut owner, ROOM, "owner").await;
    unlock_created_room(&mut owner, ROOM).await;
    join_room(&mut member, ROOM, "member").await;

    let set_moderator = Iq::Set {
        from: None,
        to: Some(ROOM.parse().expect("room JID")),
        id: "make-moderator".into(),
        payload: Element::builder("query", NS_MUC_ADMIN)
            .append(
                Element::builder("item", NS_MUC_ADMIN)
                    .attr(xml_ncname!("nick").to_owned(), "member")
                    .attr(xml_ncname!("role").to_owned(), "moderator")
                    .build(),
            )
            .build(),
    };
    assert!(matches!(
        round_trip(&mut owner, set_moderator).await,
        Iq::Result { .. }
    ));

    let commands = discover(&mut owner, DOMAIN).await;
    let cohosted_commands = discover(&mut owner, B_DOMAIN).await;
    let hidden = discover(&mut member, DOMAIN).await;
    for node in [
        NS_ADMIN_AUDIT_LIST,
        NS_ADMIN_AUDIT_EXPORT,
        NS_ADMIN_CALLS_LIST,
        NS_ADMIN_CALLS_END,
        NS_ADMIN_CALLS_END_ALL,
    ] {
        let offered = |reply: &Element| {
            reply
                .get_child("query", DISCO_ITEMS_NS)
                .is_some_and(|query| query.children().any(|item| item.attr("node") == Some(node)))
        };
        assert!(offered(&commands), "owner is offered {node}");
        assert!(
            offered(&cohosted_commands),
            "co-hosted owner is offered {node}"
        );
        assert!(!offered(&hidden), "room moderator cannot discover {node}");
        for client in [&mut member, &mut other] {
            assert_error(&execute(client, DOMAIN, node).await, "forbidden", STANZAS);
        }
    }

    for (node, field) in [
        (
            NS_ADMIN_CALLS_END,
            Field::text_single(call_fields::BINDING_ID, room_binding.id.to_string()),
        ),
        (
            NS_ADMIN_CALLS_END_ALL,
            Field::boolean(call_fields::CONFIRM, true),
        ),
    ] {
        let prompt = successful_command(&execute(&mut owner, DOMAIN, node).await, "executing");
        let session = prompt.attr("sessionid").expect("owner command session");
        for client in [&mut member, &mut other] {
            let reply = run_command(
                client,
                DOMAIN,
                Command::new(node)
                    .with_action(Action::Cancel)
                    .with_session_id(session),
            )
            .await;
            assert_error(&reply, "forbidden", STANZAS);
        }
        let cross_cancel = run_command(
            &mut owner,
            B_DOMAIN,
            Command::new(node)
                .with_action(Action::Cancel)
                .with_session_id(session),
        )
        .await;
        assert_error(&cross_cancel, "bad-sessionid", NS_COMMANDS);
        let cross_continue = submit(&mut owner, B_DOMAIN, node, session, field).await;
        assert_error(&cross_continue, "bad-sessionid", NS_COMMANDS);
        let canceled = run_command(
            &mut owner,
            DOMAIN,
            Command::new(node)
                .with_action(Action::Cancel)
                .with_session_id(session),
        )
        .await;
        successful_command(&canceled, "canceled");
    }

    let a = successful_command(
        &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_LIST).await,
        "completed",
    );
    let b = successful_command(
        &execute(&mut owner, B_DOMAIN, NS_ADMIN_CALLS_LIST).await,
        "completed",
    );
    let items = |command: &Element| {
        command
            .get_child("x", NS_DATA_FORMS)
            .expect("list form")
            .children()
            .filter(|child| child.name() == "item")
            .cloned()
            .collect::<Vec<_>>()
    };
    let a_rows = items(&a);
    let b_rows = items(&b);
    assert_eq!(a_rows.len(), 2);
    assert_eq!(b_rows.len(), 1);
    assert_eq!(
        value(&b_rows[0], call_fields::BINDING_ID),
        b_shared.id.to_string()
    );
    let room_row = a_rows
        .iter()
        .find(|row| value(row, call_fields::KIND) == "room")
        .expect("room entry");
    assert_eq!(
        value(room_row, call_fields::BINDING_ID),
        room_binding.id.to_string()
    );
    assert_eq!(value(room_row, call_fields::ROOM), ROOM);
    assert_eq!(value(room_row, call_fields::SFU_KIND), "dedicated");
    assert_eq!(
        value(room_row, call_fields::SFU_ID),
        room_binding.provider_id.to_string()
    );

    let b_form = successful_command(
        &execute(&mut other, B_DOMAIN, NS_ADMIN_CALLS_END).await,
        "executing",
    );
    let mismatch = submit(
        &mut other,
        B_DOMAIN,
        NS_ADMIN_CALLS_END,
        b_form.attr("sessionid").expect("end session"),
        Field::text_single(call_fields::BINDING_ID, room_binding.id.to_string()),
    )
    .await;
    assert_error(&mismatch, "item-not-found", STANZAS);

    let prompt = successful_command(
        &execute(&mut owner, DOMAIN, NS_ADMIN_CALLS_END_ALL).await,
        "executing",
    );
    let confirm = selected_field(
        prompt
            .get_child("x", NS_DATA_FORMS)
            .expect("confirmation form"),
        call_fields::CONFIRM,
    );
    assert_eq!(confirm.attr("type"), Some("boolean"));
    assert!(confirm.get_child("required", NS_DATA_FORMS).is_some());
    let session = prompt.attr("sessionid").expect("end-all session");
    let replay = submit(
        &mut owner,
        B_DOMAIN,
        NS_ADMIN_CALLS_END_ALL,
        session,
        Field::boolean(call_fields::CONFIRM, true),
    )
    .await;
    assert_error(&replay, "bad-sessionid", NS_COMMANDS);
    let declined = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END_ALL,
        session,
        Field::boolean(call_fields::CONFIRM, false),
    )
    .await;
    assert_error(&declined, "bad-request", STANZAS);
    let requested = submit(
        &mut owner,
        DOMAIN,
        NS_ADMIN_CALLS_END_ALL,
        session,
        Field::boolean(call_fields::CONFIRM, true),
    )
    .await;
    successful_command(&requested, "completed");
    let now = waddle_server::time::now_ms();
    assert_eq!(
        authority.drain_due(now).await.expect("owner drain").ended,
        2
    );
    let actual = |admin: &RecordingAdmin| admin.deletes.lock().expect("provider deletes").clone();
    for (provider, call) in [(&shared, a_call), (&dedicated, room_call)] {
        let deletes = actual(provider);
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].0, call);
        assert_eq!(deletes[0].1.subject(), "waddle:owner-end-call");
    }
    let b_binding = CallBindingStore::new(b_db.clone())
        .binding(b_shared.id)
        .await
        .expect("B store")
        .expect("B binding");
    assert!(b_binding.end.is_none() && b_binding.termination_requested_at_ms.is_none());
    let a_binding = CallBindingStore::new(fixture.db.clone())
        .binding(a_shared.id)
        .await
        .expect("A store")
        .expect("A binding");
    assert_eq!(
        a_binding.end.expect("A call ended").reason.as_str(),
        "tenant_owner"
    );

    let outbox = CallTeardownOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("outbox store");
    drain_bound_call_teardown_at(&fixture.state, &outbox, now + 1_000)
        .await
        .expect("terminal Muji sweep");
    assert_notice(&mut member, ROOM, MessageType::Groupchat, &[]).await;
    let events = owner_audits(&fixture.db).await;
    let (_, ended_all) = events
        .iter()
        .find(|(kind, payload)| {
            kind == "owner_calls_end_all_requested" && payload["result"] == "succeeded"
        })
        .expect("end-all audit");
    assert_eq!(ended_all["requested_count"], 2);
    assert_eq!(
        ended_all["actor"]["tenant_owner"]["account"],
        "owner@example.com"
    );
    let b_events = owner_audits(&b_db).await;
    assert!(!b_events
        .iter()
        .any(|(kind, _)| kind == "owner_calls_end_all_requested"));
}
