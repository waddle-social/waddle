//! Participant notices on the production WebSocket and durable Muji join paths.

use std::sync::Arc;
use std::time::Duration;

use jid::{BareJid, FullJid, Jid};
use minidom::Element;
use waddle_db::DatabaseMamStorage;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::call_binding_authority::CallBindingAuthorityError;
use waddle_server::call_binding_runtime::{CallBindingManager, CallBindingManagerError};
use waddle_server::call_notices::{
    CallNotice, CallNoticeError, CallNotices, NoticeStateError, NoticeTexts,
};
use waddle_server::db::Database;
use waddle_server::server::tenant_call_settings::LanguageTag;
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    broadcast_room_system_message, call_fixture_room_registry, make_deployment_owner,
    reload_tenants, router, seed_local_account, websocket_state_with_durable_calls, WebSocketState,
};
use waddle_sfu::{CallBindingId, CallId, Identity, SfuService};
use waddle_ws_test_support::iq::{
    bound_jid, round_trip, send_iq, send_stanza, unlock_created_room,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::mam::{MamStorage, MAM_NS};
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::muc::room_registry_actor::WireClusteringClaims;
use waddle_xmpp::muc::waiting_room::FIELD_WAITING_ROOM;
use waddle_xmpp::muc::{MUC_ROOMCONFIG_NS, NS_MUC_OWNER};
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::ownership::{
    ClaimStore, Entity, EntityType, InProcessClaimStore, NodeIdentity, SharedNodeIdentity,
};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, ToElement};
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0334::{add_hint, has_hint, Hint};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    NoticeCode, NoticePayload, NoticeValue, NoticeValueName, NoticeValueText, NS_WADDLE_CALL_NOTICE,
};
use waddle_xmpp::xep::xep_waddle_livekit_transport::{
    WaddleLiveKitTransport, NS_WADDLE_LIVEKIT_TRANSPORT,
};
use waddle_xmpp_core::carbons::CARBONS_NS;
use waddle_xmpp_core::mam::ArchivedTombstone;
use waddle_xmpp_core::xep0359::add_origin_id;
use xmpp_parsers::carbons::Enable;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::Action;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

use crate::co_hosted_tenant_federation::account_db;

use super::{jingle_iq, manifest, provider};

const DOMAIN: &str = "example.com";
const ROOM: &str = "notices@muc.example.com";
const PASSWORD: &str = "participant-notices-password";
const WAIT: Duration = Duration::from_secs(10);

/// A feature's test-only notice. Real recording and caption features will
/// define their own codes, arguments and text, and will use the same sender.
struct TestNotice {
    code: &'static str,
    english: &'static str,
    norwegian: Option<&'static str>,
    consent: bool,
}

impl CallNotice for TestNotice {
    fn payload(&self) -> NoticePayload {
        NoticePayload {
            code: NoticeCode::new(self.code).expect("test notice code"),
            values: vec![NoticeValue {
                name: NoticeValueName::new("actor").expect("value name"),
                value: NoticeValueText::new("Ana & Bea"),
            }],
        }
    }

    fn consent_bearing(&self) -> bool {
        self.consent
    }

    fn texts(&self) -> NoticeTexts {
        let texts = NoticeTexts::new(self.english);
        match self.norwegian {
            Some(translation) => texts.with_translation(
                LanguageTag::parse("nb-NO").expect("test language tag"),
                translation,
            ),
            None => texts,
        }
    }
}

const ROOM_NOTICE: TestNotice = TestNotice {
    code: "test-room",
    english: "Ana & Bea started the test.",
    norwegian: Some("Ana & Bea startet testen."),
    consent: false,
};

const PERSONAL_NOTICE: TestNotice = TestNotice {
    code: "test-personal",
    english: "You are waiting.",
    norwegian: None,
    consent: false,
};

const RECORDING: TestNotice = TestNotice {
    code: "test-recording",
    english: "The test recording is active.",
    norwegian: Some("Testopptaket er aktivt."),
    consent: true,
};

const CAPTIONING: TestNotice = TestNotice {
    code: "test-captioning",
    english: "The test captions are active.",
    norwegian: None,
    consent: true,
};

const FINISHED: TestNotice = TestNotice {
    code: "test-finished",
    english: "The finished test was active.",
    norwegian: None,
    consent: true,
};

pub(crate) struct Fixture {
    pub(super) state: Arc<WebSocketState>,
    pub(super) database: Database,
    pub(crate) manager: Arc<CallBindingManager>,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        Self::with_language("nb-NO").await
    }

    async fn with_language(language: &str) -> Self {
        let mut tenant = manifest(true);
        tenant
            .calls
            .as_mut()
            .expect("call settings")
            .default_language = Some(language.to_owned());
        Self::with_tenant(&tenant).await
    }

    pub(crate) async fn with_tenant(
        tenant: &waddle_server::server::tenancy_bootstrap::TenantManifestSpec,
    ) -> Self {
        let (descriptor, provider, _) = provider();
        Self::with_provider(tenant, descriptor, provider).await
    }

    pub(super) async fn with_provider(
        tenant: &waddle_server::server::tenancy_bootstrap::TenantManifestSpec,
        descriptor: waddle_server::call_binding::ProviderDescriptor,
        provider: Arc<waddle_sfu::TenantSfu>,
    ) -> Self {
        let (state, database, manager) =
            websocket_state_with_durable_calls(descriptor, provider, tenant, None).await;
        Self::serve(state, database, manager).await
    }

    pub(super) async fn serve(
        state: Arc<WebSocketState>,
        database: Database,
        manager: Arc<CallBindingManager>,
    ) -> Self {
        state.deps.app_state.node_lifecycle.serve();
        let app = router(Arc::clone(&state)).layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state.deps.app_state.tenant_resolver),
            resolve_tenant_host,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve loopback");
        });
        Self {
            state,
            database,
            manager,
            url: format!("ws://{address}/ws"),
            server,
        }
    }

    pub(crate) async fn client(&self, localpart: &str) -> WsXmppClient {
        self.client_at(DOMAIN, localpart).await
    }

    pub(super) async fn client_at(&self, domain: &str, localpart: &str) -> WsXmppClient {
        self.register(domain, localpart).await;
        WsXmppClient::connect_and_auth_with_host(
            &self.url, domain, domain, localpart, PASSWORD, "web",
        )
        .await
        .expect("authenticate and bind")
    }

    /// Register the account `localpart` at `domain`.
    pub(super) async fn register(&self, domain: &str, localpart: &str) {
        if domain == DOMAIN {
            seed_local_account(&self.state, localpart).await;
        }
        NativeUserStore::new(account_db(&self.state, domain).global_actor().clone())
            .register(RegisterRequest {
                username: localpart.to_owned(),
                domain: domain.to_owned(),
                password: PASSWORD.to_owned(),
                email: None,
            })
            .await
            .expect("register account");
    }

    /// A stream of the registered account `localpart` at `domain` that has
    /// not bound a resource, as one that resumes a session needs.
    pub(super) async fn authenticated_at(&self, domain: &str, localpart: &str) -> WsXmppClient {
        let mut client = WsXmppClient::connect_with_host(&self.url, domain)
            .await
            .expect("connect");
        client
            .authenticate(domain, localpart, PASSWORD)
            .await
            .expect("authenticate");
        client
    }

    pub(super) async fn resource(&self, localpart: &str, resource: &str) -> WsXmppClient {
        WsXmppClient::connect_and_auth_with_host(
            &self.url, DOMAIN, DOMAIN, localpart, PASSWORD, resource,
        )
        .await
        .expect("authenticate and bind")
    }

    pub(crate) async fn creator(&self) -> WsXmppClient {
        let mut alice = self.client("alice").await;
        make_deployment_owner(&self.state, "alice").await;
        join_room(&mut alice, "alice").await;
        unlock_created_room(&mut alice, ROOM).await;
        alice
    }

    pub(super) async fn creator_with_waiting_room_off(&self) -> WsXmppClient {
        let mut owner = self.creator().await;
        set_room_level(&mut owner, &room(), "off").await;
        owner
    }

    async fn binding(&self) -> CallBindingId {
        let call = CallId::try_new(ROOM).expect("call ID");
        self.manager
            .resolve_existing(&call)
            .await
            .expect("read binding")
            .expect("incumbent call")
            .id
    }
}

pub(crate) fn room() -> BareJid {
    ROOM.parse().expect("room JID")
}

/// Set the room's waiting-room level through its owner configuration form.
pub(super) async fn set_room_level(owner: &mut WsXmppClient, room: &BareJid, level: &str) {
    let query = Element::builder("query", NS_MUC_OWNER)
        .append(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(MUC_ROOMCONFIG_NS))
                .add_field(Field::new(FIELD_WAITING_ROOM, FieldType::ListSingle).with_value(level))
                .to_element(),
        )
        .build();
    let saved = round_trip(
        owner,
        Iq::Set {
            from: None,
            to: Some(room.clone().into()),
            id: "room-waiting-room-level".to_owned(),
            payload: query,
        },
    )
    .await;
    assert!(matches!(saved, Iq::Result { .. }), "{saved:?}");
}

pub(crate) fn full_jid(client: &WsXmppClient) -> FullJid {
    bound_jid(client).try_into_full().expect("full JID")
}

pub(crate) async fn join_room(client: &mut WsXmppClient, nick: &str) {
    let join = Element::builder("presence", JABBER_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{ROOM}/{nick}"),
        )
        .append(Element::builder("x", NS_MUC).build())
        .build();
    send_stanza(client, join).await;
    // Room subject is the final join response, after the self-presence.
    let frames = client
        .recv_until(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.get_child("subject", JABBER_CLIENT).is_some()
                    || element.attr("type") == Some("error")
            })
        })
        .await
        .expect("MUC join response");
    assert!(
        frames.iter().all(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.attr("type") != Some("error"))
        }),
        "MUC join failed: {frames:?}"
    );
}

/// Find a room-authored message by body alone, as a feature-unaware client
/// does. No knowledge of the notice namespace or its code is required.
fn readable_message(frame: &str) -> Option<Message> {
    let message = Message::try_from(frame.parse::<Element>().ok()?).ok()?;
    (message.from.as_ref() == Some(&Jid::from(room())) && !message.bodies.is_empty())
        .then_some(message)
}

pub(super) async fn receive_body(client: &mut WsXmppClient, expected: &str) -> Message {
    let frame = client
        .recv_matching_within(WAIT, |frame| {
            readable_message(frame)
                .is_some_and(|message| message.bodies.values().any(|body| body == expected))
        })
        .await
        .expect("body-only client receives notice");
    readable_message(&frame).expect("readable message")
}

fn assert_notice(
    message: &Message,
    recipient: &FullJid,
    kind: MessageType,
    lang: &str,
    body: &str,
    notice: &TestNotice,
) {
    assert_eq!(message.from, Some(Jid::from(room())));
    assert_eq!(message.to, Some(Jid::from(recipient.clone())));
    assert_eq!(message.type_, kind);
    assert_eq!(message.bodies.len(), 1);
    assert_eq!(
        message.bodies.get(&Lang::from(lang)).map(String::as_str),
        Some(body)
    );
    assert!(has_hint(message, Hint::NoStore));
    assert_eq!(
        message
            .payloads
            .iter()
            .find(|p| p.ns() == NS_WADDLE_CALL_NOTICE),
        Some(&notice.payload().to_element()),
    );
}

pub(super) async fn assert_no_notice(client: &mut WsXmppClient) {
    let result = client
        .recv_matching_within(Duration::from_secs(1), |frame| {
            readable_message(frame).is_some()
                || frame.parse::<Element>().is_ok_and(|element| {
                    element.is("message", JABBER_CLIENT)
                        && (element.has_child("received", CARBONS_NS)
                            || element.has_child("sent", CARBONS_NS))
                })
        })
        .await;
    let error = result.expect_err("unexpected room body or carbon copy");
    assert!(error.contains("Timeout"), "connection failed: {error}");
}

pub(super) async fn assert_room_archive_empty(client: &mut WsXmppClient) {
    let query = Iq::Set {
        from: None,
        to: Some(room().into()),
        id: "notice-archive".to_owned(),
        payload: Element::builder("query", MAM_NS).build(),
    };
    send_iq(client, query).await;
    let frames = client
        .recv_until(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "iq" && element.attr("id") == Some("notice-archive")
            })
        })
        .await
        .expect("archive query reply");
    let result = frames
        .last()
        .expect("archive query result")
        .parse::<Element>()
        .expect("valid archive result");
    assert_eq!(result.attr("type"), Some("result"), "{frames:?}");
    assert!(result.get_child("fin", MAM_NS).is_some(), "{frames:?}");
    assert!(
        !frames.iter().any(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.get_child("result", MAM_NS).is_some())
        }),
        "participant notices must never appear in the room archive: {frames:?}"
    );
}

#[tokio::test]
async fn body_only_clients_receive_room_and_personal_notices_without_archive() {
    let fixture = Fixture::with_language("nb").await;
    let mut alice = fixture.creator().await;
    let mut bob = fixture.client("bob").await;
    let mut outsider = fixture.client("outsider").await;
    join_room(&mut bob, "bob").await;
    let mut bob_phone = WsXmppClient::connect_and_auth_with_host(
        &fixture.url,
        DOMAIN,
        DOMAIN,
        "bob",
        PASSWORD,
        "phone",
    )
    .await
    .expect("authenticate Bob's other resource");
    let enabled = round_trip(&mut bob_phone, Iq::from_set("phone-carbons", Enable)).await;
    assert!(matches!(enabled, Iq::Result { .. }), "{enabled:?}");

    let notices = CallNotices::new(&fixture.state);
    notices
        .send_room(&room(), &ROOM_NOTICE)
        .await
        .expect("send room notice");
    for client in [&mut alice, &mut bob] {
        let message = receive_body(client, ROOM_NOTICE.norwegian.expect("translated text")).await;
        assert_notice(
            &message,
            &full_jid(client),
            MessageType::Groupchat,
            "nb-NO",
            ROOM_NOTICE.norwegian.expect("translated text"),
            &ROOM_NOTICE,
        );
    }
    let bob_jid = full_jid(&bob);
    notices
        .send_personal(&room(), &bob_jid, &PERSONAL_NOTICE)
        .await
        .expect("send personal notice");
    let message = receive_body(&mut bob, PERSONAL_NOTICE.english).await;
    assert_notice(
        &message,
        &bob_jid,
        MessageType::Normal,
        "en",
        PERSONAL_NOTICE.english,
        &PERSONAL_NOTICE,
    );
    assert!(has_hint(&message, Hint::NoCopy));
    assert_no_notice(&mut alice).await;
    assert_no_notice(&mut outsider).await;
    assert_no_notice(&mut bob_phone).await;
    assert_room_archive_empty(&mut alice).await;
}

#[tokio::test]
async fn notice_guards_reject_wrong_delivery_modes_and_inactive_bindings() {
    let fixture = Fixture::start().await;
    let mut alice = fixture.creator().await;
    join_call(&mut alice, "notice-guard-owner").await;
    let binding = fixture.binding().await;
    let room = room();
    let notices = CallNotices::new(&fixture.state);

    assert!(matches!(
        notices.send_room(&room, &RECORDING).await,
        Err(CallNoticeError::ConsentRequiresActivation)
    ));
    assert!(matches!(
        notices
            .send_personal(&room, &full_jid(&alice), &RECORDING)
            .await,
        Err(CallNoticeError::ConsentRequiresActivation)
    ));
    assert!(matches!(
        notices.activate(&room, binding, &ROOM_NOTICE).await,
        Err(CallNoticeError::NotConsentBearing)
    ));

    let other_binding = CallBindingId::from_uuid(uuid::Uuid::nil());
    for result in [
        notices.activate(&room, other_binding, &RECORDING).await,
        notices
            .deactivate(&room, other_binding, &RECORDING.payload().code)
            .await,
    ] {
        assert!(
            matches!(
                result,
                Err(CallNoticeError::Binding(
                    CallBindingManagerError::Authority(CallBindingAuthorityError::Notice(
                        NoticeStateError::InactiveBinding
                    ))
                ))
            ),
            "{result:?}"
        );
    }
    assert_no_notice(&mut alice).await;
}

#[tokio::test]
async fn room_notice_is_not_fanned_out_after_ownership_loss() {
    let fixture = Fixture::start().await;
    let room = room();
    let registry = call_fixture_room_registry(&fixture.state, &room);
    let claims = Arc::new(InProcessClaimStore::new());
    let local = NodeIdentity::new("local", "one");
    registry
        .ask(WireClusteringClaims {
            claim_store: claims.clone(),
            node_identity: SharedNodeIdentity::new(local.clone()),
            durable_store: None,
            rollout_backoff: None,
        })
        .await
        .expect("wire room claims");
    let mut alice = fixture.creator().await;
    let notices = CallNotices::new(&fixture.state);
    notices
        .send_room(&room, &ROOM_NOTICE)
        .await
        .expect("current owner can send a room notice");
    receive_body(&mut alice, ROOM_NOTICE.norwegian.expect("translated text")).await;

    let entity = Entity::new(EntityType::RoomActor, room.to_string());
    let claim = claims
        .current_claim(&entity)
        .await
        .expect("read room claim")
        .expect("local room claim");
    claims
        .release(&entity, &local, claim.claim_epoch)
        .await
        .expect("release local claim");
    claims
        .acquire(&entity, &NodeIdentity::new("replacement", "one"))
        .await
        .expect("replace room owner");

    let delivery = notices.send_room(&room, &ROOM_NOTICE).await;
    assert_no_notice(&mut alice).await;
    assert!(matches!(
        delivery,
        Err(CallNoticeError::DeliveryUnavailable)
    ));
}

#[tokio::test]
async fn no_store_room_system_message_cannot_replay_a_tombstoned_origin() {
    let fixture = Fixture::start().await;
    let mut alice = fixture.creator().await;
    let room = room();
    let mut message = Message::new_with_type(MessageType::Groupchat, None);
    message.from = Some(room.clone().into());
    let body = "Room-authored message.";
    message.bodies.insert(Lang::from("en"), body.to_owned());
    add_origin_id(&mut message, "system-message-retry");
    let archived = broadcast_room_system_message(&fixture.state, room.clone(), message.clone())
        .await
        .expect("send original system message");
    receive_body(&mut alice, body).await;
    let mam = DatabaseMamStorage::new(fixture.database.clone());
    assert!(mam
        .replace_with_tombstone(
            &archived,
            ArchivedTombstone {
                retraction_id: None,
                stamp: chrono::Utc::now(),
                moderation: None,
                reason: None,
                replaces_id: None,
                sender_scope: None,
            },
        )
        .await
        .expect("retract original system message"));

    add_hint(&mut message, Hint::NoStore);
    let delivery = broadcast_room_system_message(&fixture.state, room, message).await;
    assert_no_notice(&mut alice).await;
    assert!(delivery.is_none());
}

fn is_token(frame: &str) -> bool {
    let Ok(element) = frame.parse::<Element>() else {
        return false;
    };
    let Some(jingle) = element.get_child("jingle", NS_JINGLE) else {
        return false;
    };
    jingle.attr("action") == Some("session-accept")
        && jingle
            .children()
            .filter_map(|content| content.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT))
            .any(|transport| {
                matches!(
                    WaddleLiveKitTransport::try_from(transport),
                    Ok(WaddleLiveKitTransport::Issued(_))
                )
            })
}

pub(crate) async fn join_call_response(client: &mut WsXmppClient, sid: &str) -> Vec<String> {
    let iq = jingle_iq(
        &full_jid(client),
        "calls.example.com".parse().expect("mixer"),
        sid,
        Action::SessionInitiate,
        Some(ROOM),
    );
    let id = iq.id().to_owned();
    send_iq(client, iq).await;
    client
        .recv_until(|frame| {
            is_token(frame)
                || frame.parse::<Element>().is_ok_and(|element| {
                    element.name() == "iq"
                        && element.attr("id") == Some(id.as_str())
                        && element.attr("type") == Some("error")
                })
        })
        .await
        .expect("Muji media response")
}

pub(crate) async fn join_call(client: &mut WsXmppClient, sid: &str) -> Vec<String> {
    let frames = join_call_response(client, sid).await;
    assert!(
        frames.last().is_some_and(|frame| is_token(frame)),
        "join declined: {frames:?}"
    );
    frames
}

#[tokio::test]
async fn active_consent_notices_precede_the_joiners_media_token() {
    let fixture = Fixture::start().await;
    let mut alice = fixture.creator().await;
    join_call(&mut alice, "notice-owner").await;
    let binding = fixture.binding().await;
    let notices = CallNotices::new(&fixture.state);
    let invalid = TestNotice {
        code: "test-invalid",
        english: "Invalid XML body\0.",
        norwegian: None,
        consent: true,
    };
    assert!(notices.activate(&room(), binding, &invalid).await.is_err());
    for notice in [&RECORDING, &CAPTIONING, &FINISHED] {
        notices
            .activate(&room(), binding, notice)
            .await
            .expect("activate consent notice");
        let text = notice.norwegian.unwrap_or(notice.english);
        receive_body(&mut alice, text).await;
    }
    assert_room_archive_empty(&mut alice).await;
    notices
        .deactivate(&room(), binding, &FINISHED.payload().code)
        .await
        .expect("deactivate notice");

    // Live policy changes also govern replay: an English-default room does
    // not retain the old Norwegian text in its active state.
    reload_tenants(&fixture.state, &[manifest(true)]);
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    let frames = join_call(&mut bob, "notice-joiner").await;
    let replay_messages: Vec<_> = frames
        .iter()
        .take(frames.len() - 1)
        .filter_map(|frame| readable_message(frame))
        .collect();
    assert_eq!(
        replay_messages.len(), 2,
        "the two active notices (not the finished one) must be readable before the token: {frames:?}"
    );
    for notice in [&RECORDING, &CAPTIONING] {
        let replay = replay_messages
            .iter()
            .find(|message| message.bodies.values().any(|body| body == notice.english))
            .expect("body-only client received active notice before media token");
        assert_notice(
            replay,
            &full_jid(&bob),
            MessageType::Normal,
            "en",
            notice.english,
            notice,
        );
    }
    assert_no_notice(&mut bob).await;
}

#[tokio::test]
async fn unavailable_notice_language_refuses_the_join_with_a_retryable_error() {
    let fixture = Fixture::start().await;
    let mut alice = fixture.creator().await;
    join_call(&mut alice, "notice-language-owner").await;
    let binding = fixture.binding().await;
    let notices = CallNotices::new(&fixture.state);
    notices
        .activate(&room(), binding, &RECORDING)
        .await
        .expect("activate consent");
    receive_body(&mut alice, RECORDING.norwegian.expect("translated text")).await;

    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;

    let mut refused = manifest(true);
    refused
        .calls
        .as_mut()
        .expect("calls block")
        .default_language = Some("invalid language tag".to_owned());
    let resolver = &fixture.state.deps.app_state.tenant_resolver;
    let (table, rejections) = resolver.build_table_isolated(&[refused]);
    assert_eq!(rejections.len(), 1, "{rejections:?}");
    resolver.replace_table(table);
    let owner = resolver
        .tenant_for_muc_domain(room().domain().as_str())
        .expect("room tenant stays active");
    assert!(resolver.call_settings(&owner.tenant_id).is_none());
    assert_eq!(fixture.binding().await, binding);

    let frames = join_call_response(&mut bob, "notice-language-joiner").await;
    assert!(frames.iter().all(|frame| !is_token(frame)), "{frames:?}");
    let response = frames
        .last()
        .expect("error frame")
        .parse::<Element>()
        .expect("error XML");
    let Iq::Error { error, .. } = Iq::try_from(response).expect("IQ response") else {
        panic!("expected an IQ error: {frames:?}");
    };
    assert!(
        matches!(error.type_, ErrorType::Wait | ErrorType::Cancel),
        "{frames:?}"
    );
    assert_eq!(
        error.defined_condition,
        DefinedCondition::ServiceUnavailable,
        "{frames:?}"
    );
    let call = CallId::try_new(ROOM).expect("call");
    let alice_identity = Identity::from_jid(full_jid(&alice));
    let bob_identity = Identity::from_jid(full_jid(&bob));
    assert!(fixture
        .manager
        .router()
        .has_call_participant(&call, &alice_identity));
    assert!(!fixture
        .manager
        .router()
        .has_call_participant(&call, &bob_identity));
}

#[tokio::test]
async fn unreadable_active_consent_state_refuses_the_join_without_a_token() {
    let fixture = Fixture::start().await;
    let mut alice = fixture.creator().await;
    join_call(&mut alice, "notice-corruption-owner").await;
    let binding = fixture.binding().await;
    let notices = CallNotices::new(&fixture.state);
    notices
        .activate(&room(), binding, &RECORDING)
        .await
        .expect("activate consent");
    receive_body(&mut alice, RECORDING.norwegian.expect("translated text")).await;

    // Simulate durable state that a server cannot interpret. A failed read
    // cannot be confused with an empty consent set.
    let changed = fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_active_notices SET notice_json=? WHERE binding_id=?",
            waddle_server::db_params!["{", binding.to_string()],
        )
        .await
        .expect("corrupt stored notice");
    assert_eq!(changed, 1);

    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    let refusal = join_call_response(&mut bob, "notice-corrupt-state").await;
    assert!(refusal.iter().all(|frame| !is_token(frame)));
    let error = refusal
        .last()
        .expect("error frame")
        .parse::<Element>()
        .expect("error XML");
    assert_eq!(error.attr("type"), Some("error"), "{refusal:?}");
    let call = CallId::try_new(ROOM).expect("call");
    let bob_identity = Identity::from_jid(full_jid(&bob));
    assert!(
        !fixture
            .manager
            .router()
            .has_call_participant(&call, &bob_identity),
        "a refused join must not register a media participant"
    );

    // Repair the active record and confirm the same joiner can get a
    // credential with the readable consent notice in front of it.
    notices
        .activate(&room(), binding, &RECORDING)
        .await
        .expect("repair active consent");
    let text = RECORDING.norwegian.expect("translated text");
    receive_body(&mut alice, text).await;
    receive_body(&mut bob, text).await;
    let frames = join_call(&mut bob, "notice-repaired-state").await;
    let replay = frames
        .iter()
        .take(frames.len() - 1)
        .filter_map(|frame| readable_message(frame))
        .find(|message| message.bodies.values().any(|body| body == text))
        .expect("repaired consent precedes the token");
    assert_notice(
        &replay,
        &full_jid(&bob),
        MessageType::Normal,
        "nb-NO",
        text,
        &RECORDING,
    );
}
