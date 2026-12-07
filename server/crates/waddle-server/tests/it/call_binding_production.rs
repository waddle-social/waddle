//! Production WebSocket Jingle gate, continuation and durable binding manager.
#![cfg(feature = "test-support")]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use minidom::Element;
use waddle_server::call_binding::{CallBindingStore, ProviderDescriptor, ProviderState};
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    dispatch_bound_iq, register_test_connection, reload_tenants, seed_local_account,
    websocket_state_with_durable_calls, WebSocketState,
};
use waddle_sfu::{
    ApiKey, ApiSecret, CallBindingId, CallId, Identity, ListedRoom, LiveKitAdmin, LiveKitSfu,
    MediaCapabilities, ParticipantAttributes, RoomOccupancy, SfuConfig, SfuError, TenantSfu,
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

fn provider() -> (ProviderDescriptor, Arc<TenantSfu>) {
    let config = SfuConfig {
        api_key: ApiKey::new("fixture-binding-key"),
        api_secret: ApiSecret::from_text(SECRET).expect("fixture secret"),
        webhook_secret: ApiSecret::from_text(SECRET).expect("fixture secret"),
        ws_url: WebsocketUrl::try_new(PROVIDER_URL.parse().expect("URL")).expect("endpoint"),
        turn_host: TurnHost::new("turn.example.test"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-only-turn-secret"),
        token_ttl: chrono::Duration::seconds(60),
        turn_ttl: chrono::Duration::seconds(60),
    };
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let provider = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        config,
        Arc::new(EmptyAdmin),
    ))));
    (descriptor, provider)
}

fn manifest(enabled: bool) -> TenantManifestSpec {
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

fn call_id(sid: &str) -> CallId {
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
    expected_provider: (&str, &str),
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
        assert_eq!(transport.attr("url"), Some(expected_provider.0));
        assert_eq!(transport.attr("room"), Some(call.as_str()));
        let jwt = transport
            .children()
            .find(|child| child.name() == "token")
            .expect("join token")
            .text();
        #[derive(serde::Deserialize)]
        struct Claims {
            attributes: ParticipantAttributes,
        }
        let claims = jsonwebtoken::decode::<Claims>(
            &jwt,
            &jsonwebtoken::DecodingKey::from_secret(expected_provider.1.as_bytes()),
            &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
        )
        .expect("verify token")
        .claims;
        assert_eq!(claims.attributes.binding_id, Some(binding.id));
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
async fn strict_jingle_admission_persists_before_delivery_and_retains_incumbent_through_replacement_and_disable(
) {
    let secrets = tempfile::tempdir().expect("secrets directory");
    let tenant_secrets = secrets.path().join("example.com");
    std::fs::create_dir(&tenant_secrets).expect("tenant secrets directory");
    std::fs::write(tenant_secrets.join("api-secret"), REPLACEMENT_SECRET)
        .expect("replacement API secret");
    std::fs::write(tenant_secrets.join("turn-secret"), "fixture-turn-secret")
        .expect("replacement TURN secret");
    let (descriptor, provider) = provider();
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
        (PROVIDER_URL, SECRET),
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
        (REPLACEMENT_URL, REPLACEMENT_SECRET),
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
        (PROVIDER_URL, SECRET),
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
