//! Every runtime path of one server process acts for the tenant of the
//! stanza, connection or account it handles, never for the process's
//! default tenant (ADR-0021 tenant isolation).
//!
//! The server hosts three tenants on one WebSocket endpoint: `example.com`
//! (the default tenant), `rawkode.chat` (served at `waddle.rawkode.chat`)
//! and `other.test`. Each client is routed to its tenant by the HTTP `Host`
//! of its upgrade. The cases exercise the non-default tenant `rawkode.chat`
//! as its own accounts use it: its rooms, direct messages online and
//! offline, Carbons, presence, uploads, and what it lists, and check that
//! one tenant never sees another's rooms.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::sync::Arc;
use std::time::Duration;

use minidom::Element;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::db::actor::DbExecute;
use waddle_server::destination::{
    RemoteOutbound, RemoteRoute, RemoteRouteOutcome, UnroutableReason,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    make_server_owner, reload_tenants, router, websocket_state_with_tenants_and_route,
    WebSocketState,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId};
use waddle_xmpp::pubsub::NodeConfig;
use waddle_xmpp_core::xep0472::PUBSUB_NODE_FEED;
use xmpp_parsers::message::{Lang, Message};

const TENANT: &str = "rawkode.chat";
const TENANT_HOST: &str = "waddle.rawkode.chat";
const TENANT_MUC: &str = "muc.rawkode.chat";
const ROOM: &str = "lounge@muc.rawkode.chat";
const PASSWORD: &str = "correct horse battery staple";
const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_CARBONS: &str = "urn:xmpp:carbons:2";
const NS_UPLOAD: &str = "urn:xmpp:http:upload:0";
const NS_DELAY: &str = "urn:xmpp:delay";
const NS_INBOX: &str = "urn:xmpp:inbox:1";
const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_ROSTER: &str = "jabber:iq:roster";
const NS_SM: &str = "urn:xmpp:sm:3";
const NS_ATOM: &str = "http://www.w3.org/2005/Atom";

/// How long a case waits for something that should arrive.
const ARRIVES: Duration = Duration::from_secs(10);
/// How long a case waits before concluding that nothing arrives.
const QUIET: Duration = Duration::from_secs(1);

fn tenant(tenant_id: &str, host: &str) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins: vec![format!("admin@{tenant_id}")],
        placement_mode: None,
        hostnames: vec![host.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: TenantFederationSpec::default(),
        rooms: None,
        ..Default::default()
    }
}

/// The three-tenant server, serving its WebSocket endpoint behind the
/// strict `Host` routing production mounts it under.
struct Server {
    state: Arc<WebSocketState>,
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A remote route that records every domain it is offered a stanza for
/// and refuses the stanza, as a deployment with S2S off does.
#[derive(Default)]
struct RecordingRoute {
    offered: std::sync::Mutex<Vec<String>>,
}

impl RecordingRoute {
    fn offered(&self) -> Vec<String> {
        self.offered.lock().expect("recorded offers").clone()
    }
}

#[async_trait::async_trait]
impl RemoteRoute for RecordingRoute {
    async fn route(&self, outbound: RemoteOutbound) -> RemoteRouteOutcome {
        self.offered.lock().expect("recorded offers").push(
            outbound
                .destination()
                .address()
                .domain()
                .as_str()
                .to_owned(),
        );
        RemoteRouteOutcome::Unroutable {
            reason: UnroutableReason::FederationDisabled,
            outbound: Box::new(outbound),
        }
    }
}

fn three_tenants() -> Vec<TenantManifestSpec> {
    vec![
        tenant("example.com", "example.com"),
        tenant(TENANT, TENANT_HOST),
        tenant("other.test", "other.test"),
    ]
}

impl Server {
    async fn start() -> Self {
        Self::start_with_route(None).await
    }

    /// The server whose remote route is `route`.
    async fn start_with_route(route: Option<Arc<dyn RemoteRoute>>) -> Self {
        let state = websocket_state_with_tenants_and_route(&three_tenants(), route).await;
        let resolver = Arc::clone(&state.deps.app_state.tenant_resolver);
        let app = router(Arc::clone(&state)).layer(axum::middleware::from_fn_with_state(
            resolver,
            resolve_tenant_host,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            state,
            url: format!("ws://{address}/ws"),
            task,
        }
    }

    /// Register `localpart@domain`, as a sign-in at that tenant does.
    async fn register(&self, domain: &str, localpart: &str) {
        let _ = NativeUserStore::new(self.state.deps.app_state.db_pool.global_actor().clone())
            .register(RegisterRequest {
                username: localpart.to_owned(),
                domain: domain.to_owned(),
                password: PASSWORD.to_owned(),
                email: None,
            })
            .await;
    }

    /// An authenticated client of `localpart@domain`, reached at `host`.
    async fn client(&self, host: &str, domain: &str, localpart: &str, resource: &str) -> Client {
        self.register(domain, localpart).await;
        let ws = WsXmppClient::connect_and_auth_with_host(
            &self.url, host, domain, localpart, PASSWORD, resource,
        )
        .await
        .expect("authenticated client");
        Client(ws)
    }

    /// An account of the non-default tenant.
    async fn tenant_client(&self, localpart: &str, resource: &str) -> Client {
        self.client(TENANT_HOST, TENANT, localpart, resource).await
    }

    /// `localpart@domain` may create rooms, as a tenant's owner may.
    async fn owner(&self, domain: &str, localpart: &str) {
        make_server_owner(&self.state, &[localpart, "@", domain].concat()).await;
    }
}

struct Client(WsXmppClient);

impl Client {
    async fn send(&mut self, stanza: Element) {
        self.0
            .send(&String::from(&stanza))
            .await
            .expect("send stanza");
    }

    /// The next stanza within `budget` that `found` accepts.
    async fn receives(
        &mut self,
        budget: Duration,
        found: impl Fn(&Element) -> bool,
    ) -> Option<Element> {
        self.0
            .recv_matching_within(budget, |frame| {
                frame
                    .parse::<Element>()
                    .is_ok_and(|element| found(&element))
            })
            .await
            .ok()
            .and_then(|frame| frame.parse().ok())
    }

    async fn presence(&mut self) {
        self.send(Element::builder("presence", "jabber:client").build())
            .await;
    }

    /// Send a join of `room` as `nick`, and return the first presence from
    /// that occupant address: the room's own presence, or its refusal.
    async fn join(&mut self, room: &str, nick: &str) -> Element {
        let occupant = [room, "/", nick].concat();
        self.send(
            Element::builder("presence", "jabber:client")
                .attr(attr!("to"), occupant.as_str())
                .append(Element::builder("x", NS_MUC).build())
                .build(),
        )
        .await;
        let presence = self
            .receives(ARRIVES, |stanza| {
                stanza.name() == "presence" && stanza.attr("from") == Some(occupant.as_str())
            })
            .await
            .expect("an answer to the join");
        if statuses(&presence).contains(&"201".to_owned()) {
            waddle_ws_test_support::iq::unlock_created_room(&mut self.0, room).await;
        }
        presence
    }

    async fn message(&mut self, to: &str, type_: &str, id: &str, text: &str) {
        self.send(
            Element::builder("message", "jabber:client")
                .attr(attr!("to"), to)
                .attr(attr!("type"), type_)
                .attr(attr!("id"), id)
                .append(
                    Element::builder("body", "jabber:client")
                        .append(text)
                        .build(),
                )
                .build(),
        )
        .await;
    }

    async fn iq(&mut self, type_: &str, to: Option<&str>, id: &str, payload: Element) -> Element {
        let mut iq = Element::builder("iq", "jabber:client")
            .attr(attr!("type"), type_)
            .attr(attr!("id"), id);
        if let Some(to) = to {
            iq = iq.attr(attr!("to"), to);
        }
        self.send(iq.append(payload).build()).await;
        self.receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some(id)
        })
        .await
        .expect("the answer to the request")
    }

    /// The `<message/>` with `body` this client receives next.
    async fn receives_body(&mut self, body_text: &str) -> Option<Element> {
        self.receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some(body_text)
        })
        .await
    }
}

fn statuses(presence: &Element) -> Vec<String> {
    presence
        .children()
        .filter(|child| child.is("x", NS_MUC_USER))
        .flat_map(Element::children)
        .filter(|child| child.name() == "status")
        .filter_map(|status| status.attr("code").map(str::to_owned))
        .collect()
}

fn body(message: &Element) -> Option<String> {
    message
        .children()
        .find(|child| child.name() == "body")
        .map(Element::text)
}

fn query(ns: &str) -> Element {
    Element::builder("query", ns).build()
}

fn item_jids(result: &Element) -> Vec<String> {
    result
        .children()
        .filter(|child| child.is("query", NS_DISCO_ITEMS))
        .flat_map(Element::children)
        .filter(|child| child.name() == "item")
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

fn features(result: &Element) -> Vec<String> {
    result
        .children()
        .filter(|child| child.is("query", NS_DISCO_INFO))
        .flat_map(Element::children)
        .filter(|child| child.name() == "feature")
        .filter_map(|feature| feature.attr("var").map(str::to_owned))
        .collect()
}

/// The forwarded messages a MAM query's results carry, by body.
fn archived_bodies(results: &[Element]) -> Vec<String> {
    results
        .iter()
        .filter_map(|message| message.children().find(|child| child.is("result", NS_MAM)))
        .flat_map(|result| result.children().filter(|c| c.is("forwarded", NS_FORWARD)))
        .flat_map(|forwarded| forwarded.children().filter(|c| c.name() == "message"))
        .filter_map(body)
        .collect()
}

/// Query `archive` (or the account's own archive) and collect the result
/// messages until the query's answer.
async fn mam_query(client: &mut Client, archive: Option<&str>, id: &str) -> Vec<Element> {
    let mut iq = Element::builder("iq", "jabber:client")
        .attr(attr!("type"), "set")
        .attr(attr!("id"), id);
    if let Some(archive) = archive {
        iq = iq.attr(attr!("to"), archive);
    }
    client
        .send(
            iq.append(
                Element::builder("query", NS_MAM)
                    .attr(attr!("queryid"), id)
                    .build(),
            )
            .build(),
        )
        .await;
    let mut results = Vec::new();
    loop {
        let stanza = client
            .receives(ARRIVES, |stanza| {
                (stanza.name() == "iq" && stanza.attr("id") == Some(id))
                    || (stanza.name() == "message"
                        && stanza
                            .children()
                            .any(|c| c.is("result", NS_MAM) && c.attr("queryid") == Some(id)))
            })
            .await
            .expect("the archive's answer");
        if stanza.name() == "iq" {
            assert_eq!(stanza.attr("type"), Some("result"), "{stanza:?}");
            return results;
        }
        results.push(stanza);
    }
}

/// `bob@rawkode.chat` creates and enters [`ROOM`] on his own tenant's MUC
/// service; `carol@rawkode.chat` enters it; both see each other and the
/// room's messages, and the room's archive keeps them.
#[tokio::test]
async fn a_tenant_account_uses_a_room_of_its_own_tenant() {
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "bob enters: {own:?}");
    assert!(statuses(&own).contains(&"110".to_owned()), "{own:?}");

    let mut carol = server.tenant_client("carol", "phone").await;
    let joined = carol.join(ROOM, "carol").await;
    assert_eq!(joined.attr("type"), None, "carol enters: {joined:?}");
    bob.receives(ARRIVES, |stanza| {
        stanza.name() == "presence" && stanza.attr("from") == Some("lounge@muc.rawkode.chat/carol")
    })
    .await
    .expect("carol's presence for bob");

    bob.message(ROOM, "groupchat", "g1", "hello lounge").await;
    let at_carol = carol
        .receives_body("hello lounge")
        .await
        .expect("bob's message at carol");
    assert_eq!(at_carol.attr("from"), Some("lounge@muc.rawkode.chat/bob"));
    bob.receives_body("hello lounge")
        .await
        .expect("bob's message reflected");

    let archived = mam_query(&mut carol, Some(ROOM), "mam-room").await;
    assert_eq!(archived_bodies(&archived), vec!["hello lounge".to_owned()]);

    let info = carol
        .iq("get", Some(ROOM), "room-info", query(NS_DISCO_INFO))
        .await;
    assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    assert!(
        features(&info).contains(&NS_MUC.to_owned()),
        "room disco#info: {info:?}"
    );
}

/// A tenant's MUC service lists only that tenant's rooms, to its own
/// accounts, and another tenant's account never learns of them.
#[tokio::test]
async fn one_tenant_never_lists_another_tenants_rooms() {
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    server.owner("example.com", "alice").await;
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    let own = alice.join("plaza@muc.example.com", "alice").await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    let listed = bob
        .iq("get", Some(TENANT_MUC), "items-bob", query(NS_DISCO_ITEMS))
        .await;
    let rooms = item_jids(&listed);
    assert!(rooms.contains(&ROOM.to_owned()), "{listed:?}");
    assert!(
        rooms.iter().all(|room| room.ends_with("@muc.rawkode.chat")),
        "bob sees only his tenant's rooms: {listed:?}"
    );

    let listed = alice
        .iq(
            "get",
            Some("muc.example.com"),
            "items-alice",
            query(NS_DISCO_ITEMS),
        )
        .await;
    let rooms = item_jids(&listed);
    assert!(
        rooms.iter().all(|room| room.ends_with("@muc.example.com")),
        "alice sees only her tenant's rooms: {listed:?}"
    );
}

/// Two accounts of the non-default tenant exchange a direct message while
/// both are online, and the recipient's other resource with Carbons on
/// receives a copy of what the sender's other resource sent.
#[tokio::test]
async fn direct_messages_and_carbons_flow_between_accounts_of_a_tenant() {
    let server = Server::start().await;
    let mut bob = server.tenant_client("bob", "desk").await;
    bob.presence().await;
    let mut bob_phone = server.tenant_client("bob", "phone").await;
    bob_phone.presence().await;
    let enabled = bob_phone
        .iq(
            "set",
            None,
            "carbons",
            Element::builder("enable", NS_CARBONS).build(),
        )
        .await;
    assert_eq!(enabled.attr("type"), Some("result"), "{enabled:?}");
    let mut carol = server.tenant_client("carol", "laptop").await;
    carol.presence().await;

    bob.message("carol@rawkode.chat", "chat", "dm1", "hi carol")
        .await;
    let at_carol = carol
        .receives_body("hi carol")
        .await
        .expect("bob's message at carol");
    assert_eq!(at_carol.attr("from"), Some("bob@rawkode.chat/desk"));

    let carbon = bob_phone
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message"
                && stanza.attr("from") == Some("bob@rawkode.chat")
                && stanza.children().any(|c| c.is("sent", NS_CARBONS))
        })
        .await
        .expect("a sent carbon at bob's phone");
    assert!(
        String::from(&carbon).contains("hi carol"),
        "the carbon forwards the message: {carbon:?}"
    );
}

/// A direct message to an account of the non-default tenant that is not
/// online is accepted for it, not refused or dropped as an account of
/// another server: it lands in the recipient's own archive.
#[tokio::test]
async fn an_offline_direct_message_is_accepted_for_a_tenant_account() {
    let server = Server::start().await;
    server.register(TENANT, "carol").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    bob.presence().await;
    bob.message(
        "carol@rawkode.chat",
        "chat",
        "dm-offline",
        "while you were out",
    )
    .await;
    let bounced = bob
        .receives(QUIET, |stanza| {
            stanza.name() == "message" && stanza.attr("type") == Some("error")
        })
        .await;
    assert!(bounced.is_none(), "the message is not refused: {bounced:?}");

    let mut carol = server.tenant_client("carol", "phone").await;
    let archived = mam_query(&mut carol, None, "mam-own").await;
    assert_eq!(
        archived_bodies(&archived),
        vec!["while you were out".to_owned()],
        "the recipient's archive keeps the message"
    );
}

/// A message stored for an account of the non-default tenant while it was
/// offline is delivered at its next initial presence, stamped as delayed
/// by its own tenant's domain (XEP-0160, XEP-0203).
#[tokio::test]
async fn a_stored_message_is_delivered_with_the_tenants_stamp() {
    let server = Server::start().await;
    server.register(TENANT, "carol").await;
    let carol_jid: jid::BareJid = "carol@rawkode.chat".parse().expect("carol's JID");
    let mut stored = Message::new(Some(jid::Jid::from(carol_jid.clone())));
    stored.from = Some("bob@rawkode.chat/desk".parse().expect("bob's JID"));
    stored
        .bodies
        .insert(Lang::new(), "while you were out".to_owned());
    server
        .state
        .deps
        .protocol
        .pending_delivery_storage
        .insert(PendingRow {
            id: PendingRowId::fresh(),
            recipient: carol_jid,
            original_receipt_at: chrono::Utc::now(),
            payload: PendingPayload::Transient(Box::new(stored)),
            flushed_in_session: None,
            outbound_sequence: None,
        })
        .await
        .expect("a stored message");

    let mut carol = server.tenant_client("carol", "phone").await;
    carol.presence().await;
    let delivered = carol
        .receives_body("while you were out")
        .await
        .expect("the stored message on sign-in");
    let delay = delivered
        .children()
        .find(|child| child.is("delay", NS_DELAY))
        .expect("a delay stamp");
    assert_eq!(delay.attr("from"), Some(TENANT), "{delivered:?}");
}

/// Mutually subscribed accounts of the non-default tenant see each
/// other's presence.
#[tokio::test]
async fn presence_flows_between_subscribed_accounts_of_a_tenant() {
    let server = Server::start().await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let mut carol = server.tenant_client("carol", "phone").await;
    carol.presence().await;
    bob.presence().await;
    let subscribe = |to: &str, type_: &str| {
        Element::builder("presence", "jabber:client")
            .attr(attr!("to"), to)
            .attr(attr!("type"), type_)
            .build()
    };
    bob.send(subscribe("carol@rawkode.chat", "subscribe")).await;
    carol
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence" && stanza.attr("type") == Some("subscribe")
        })
        .await
        .expect("bob's request at carol");
    carol
        .send(subscribe("bob@rawkode.chat", "subscribed"))
        .await;
    carol.send(subscribe("bob@rawkode.chat", "subscribe")).await;
    bob.receives(ARRIVES, |stanza| {
        stanza.name() == "presence" && stanza.attr("type") == Some("subscribe")
    })
    .await
    .expect("carol's request at bob");
    bob.send(subscribe("carol@rawkode.chat", "subscribed"))
        .await;

    // A new available presence of bob's reaches carol, now subscribed.
    bob.send(
        Element::builder("presence", "jabber:client")
            .append(
                Element::builder("status", "jabber:client")
                    .append("here")
                    .build(),
            )
            .build(),
    )
    .await;
    let seen = carol
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("type").is_none()
                && stanza.attr("from") == Some("bob@rawkode.chat/desk")
        })
        .await;
    assert!(seen.is_some(), "carol sees bob available");
}

/// An upload slot requested by an account of the non-default tenant
/// points at its own tenant's public host.
#[tokio::test]
async fn an_upload_slot_points_at_the_tenant_host() {
    let server = Server::start().await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let slot = bob
        .iq(
            "get",
            Some("upload.rawkode.chat"),
            "slot",
            Element::builder("request", NS_UPLOAD)
                .attr(attr!("filename"), "note.txt")
                .attr(attr!("size"), "12")
                .attr(attr!("content-type"), "text/plain")
                .build(),
        )
        .await;
    let put = slot
        .get_child("slot", NS_UPLOAD)
        .and_then(|slot| slot.get_child("put", NS_UPLOAD))
        .and_then(|put| put.attr("url"))
        .unwrap_or_else(|| panic!("a slot: {slot:?}"));
    assert!(
        put.starts_with("http://waddle.rawkode.chat/")
            || put.starts_with("https://waddle.rawkode.chat/"),
        "the slot is on the tenant's host: {put}"
    );
}

fn error_condition(stanza: &Element) -> Option<String> {
    stanza
        .children()
        .find(|child| child.name() == "error")?
        .children()
        .find(|child| child.ns() == "urn:ietf:params:xml:ns:xmpp-stanzas" && child.name() != "text")
        .map(|condition| condition.name().to_owned())
}

/// Accounts of one tenant reach another tenant's services as remote
/// principals do: its room and Spaces services answer a guest (a public
/// room is described and joined with no opt-in), upload is not enabled for
/// remote principals, and its accounts are domains with no route. Nothing
/// is offered to S2S for any of them.
#[tokio::test]
async fn a_tenant_reaches_another_tenants_room_as_a_guest_and_nothing_else() {
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    for (id, to, payload) in [
        ("x-items", TENANT_MUC, query(NS_DISCO_ITEMS)),
        ("x-room", ROOM, query(NS_DISCO_INFO)),
        ("x-spaces", "spaces.rawkode.chat", query(NS_DISCO_ITEMS)),
        ("x-upload", "upload.rawkode.chat", query(NS_DISCO_INFO)),
    ] {
        let answer = alice.iq("get", Some(to), id, payload).await;
        assert_eq!(
            error_condition(&answer).as_deref(),
            guest_answer(to),
            "{to}: {answer:?}"
        );
    }

    // A guest is seated under its bare JID (XEP-0045 §7.2.9), so it asks
    // for that nick.
    let joined = alice.join(ROOM, "alice@example.com").await;
    assert_eq!(joined.attr("type"), None, "{joined:?}");

    alice
        .message("bob@rawkode.chat", "chat", "x-dm", "hello bob")
        .await;
    let bounced = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("id") == Some("x-dm")
        })
        .await
        .expect("the message is refused");
    assert_eq!(bounced.attr("type"), Some("error"), "{bounced:?}");
    assert_eq!(
        error_condition(&bounced).as_deref(),
        Some("remote-server-not-found"),
        "{bounced:?}"
    );
    let leaked = bob.receives(QUIET, |stanza| body(stanza).is_some()).await;
    assert!(leaked.is_none(), "nothing reaches bob: {leaked:?}");
}

/// The error condition a guest of another tenant gets for `to` at the
/// non-default tenant, or `None` when the service answers it.
fn guest_answer(to: &str) -> Option<&'static str> {
    match to {
        "upload.rawkode.chat" => Some("service-unavailable"),
        "bob@rawkode.chat" => Some("remote-server-not-found"),
        _ => None,
    }
}

/// XEP-0045 §9.5: the member list names each absent member by the nick it
/// would sit under. An account of another tenant always sits under its
/// bare JID (§7.2.9), so two members with one localpart never share a
/// label; an absent account of the room's tenant picks its own at join.
#[tokio::test]
async fn the_member_list_names_another_tenants_absent_member_by_bare_jid() {
    const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    server.register(TENANT, "carol").await;
    server.register("example.com", "carol").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    let admin = |items: Vec<Element>| {
        Element::builder("query", NS_MUC_ADMIN)
            .append_all(items)
            .build()
    };
    let item = |jid: Option<&str>| {
        let item = Element::builder("item", NS_MUC_ADMIN).attr(attr!("affiliation"), "member");
        match jid {
            Some(jid) => item.attr(attr!("jid"), jid).build(),
            None => item.build(),
        }
    };
    let granted = bob
        .iq(
            "set",
            Some(ROOM),
            "grant",
            admin(vec![
                item(Some("carol@rawkode.chat")),
                item(Some("carol@example.com")),
            ]),
        )
        .await;
    assert_eq!(granted.attr("type"), Some("result"), "{granted:?}");

    let listed = bob
        .iq("get", Some(ROOM), "members", admin(vec![item(None)]))
        .await;
    assert_eq!(listed.attr("type"), Some("result"), "{listed:?}");
    let mut nicks: Vec<(String, Option<String>)> = listed
        .get_child("query", NS_MUC_ADMIN)
        .into_iter()
        .flat_map(Element::children)
        .filter_map(|item| {
            Some((
                item.attr("jid")?.to_owned(),
                item.attr("nick").map(str::to_owned),
            ))
        })
        .collect();
    nicks.sort();
    assert_eq!(
        nicks,
        [
            (
                "carol@example.com".to_owned(),
                Some("carol@example.com".to_owned())
            ),
            ("carol@rawkode.chat".to_owned(), None),
        ],
        "{listed:?}"
    );
}

/// A personal mention of an account of the room's tenant that is not in an
/// open room gives that account an inbox row, read at its own tenant, and
/// the reflected message keeps the XEP-0372 reference to its address.
#[tokio::test]
async fn a_mention_reaches_a_non_member_of_the_rooms_tenant() {
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    server.register(TENANT, "carol").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    bob.send(
        Element::builder("message", "jabber:client")
            .attr(attr!("to"), ROOM)
            .attr(attr!("type"), "groupchat")
            .attr(attr!("id"), "mention")
            .append(
                Element::builder("body", "jabber:client")
                    .append("@carol look")
                    .build(),
            )
            .append(
                Element::builder("reference", "urn:xmpp:reference:0")
                    .attr(attr!("type"), "mention")
                    .attr(attr!("uri"), "xmpp:carol@rawkode.chat")
                    .build(),
            )
            .build(),
    )
    .await;
    let reflected = bob
        .receives_body("@carol look")
        .await
        .expect("the message is reflected");
    // Clients highlight a mention from its reference, so the tenant
    // account's address must survive reflection unchanged.
    let mentions: Vec<_> = reflected
        .children()
        .filter(|child| child.is("reference", "urn:xmpp:reference:0"))
        .filter_map(|reference| reference.attr("uri"))
        .collect();
    assert_eq!(mentions, ["xmpp:carol@rawkode.chat"], "{reflected:?}");

    let mut carol = server.tenant_client("carol", "phone").await;
    let mut row = None;
    for attempt in 0..50 {
        row = inbox_entry(&mut carol, ROOM, &format!("inbox-{attempt}")).await;
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(row.is_some(), "carol has an inbox row for the room");
}

/// The inbox entry `client` has for `jid`, if any.
async fn inbox_entry(client: &mut Client, jid: &str, id: &str) -> Option<Element> {
    client
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "get")
                .attr(attr!("id"), id)
                .append(
                    Element::builder("inbox", NS_INBOX)
                        .attr(attr!("messages"), "false")
                        .build(),
                )
                .build(),
        )
        .await;
    let mut found = None;
    loop {
        let stanza = client
            .receives(ARRIVES, |stanza| {
                (stanza.name() == "iq" && stanza.attr("id") == Some(id))
                    || (stanza.name() == "message"
                        && stanza.children().any(|child| child.is("entry", NS_INBOX)))
            })
            .await
            .expect("the inbox answer");
        if stanza.name() == "iq" {
            return found;
        }
        if let Some(entry) = stanza
            .children()
            .find(|child| child.is("entry", NS_INBOX) && child.attr("jid") == Some(jid))
        {
            found = Some(entry.clone());
        }
    }
}

/// An offline direct message gives its recipient an inbox row for the
/// sender, as one delivered live does.
#[tokio::test]
async fn an_offline_direct_message_gives_the_recipient_an_inbox_row() {
    let server = Server::start().await;
    server.register(TENANT, "carol").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    bob.presence().await;
    bob.message("carol@rawkode.chat", "chat", "dm-inbox", "row please")
        .await;
    let mut carol = server.tenant_client("carol", "phone").await;
    let mut row = None;
    for attempt in 0..50 {
        row = inbox_entry(
            &mut carol,
            "bob@rawkode.chat",
            &format!("dm-inbox-{attempt}"),
        )
        .await;
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(row.is_some(), "carol has an inbox row for bob");
}

/// A Space of the non-default tenant: its owner creates it on the tenant's
/// Spaces service, an account of the tenant subscribes and the owner is
/// told, and an account of another tenant subscribes to the public Space as
/// a remote principal, with no opt-in for other tenants.
#[tokio::test]
async fn a_tenant_space_serves_its_own_accounts() {
    let server = Server::start().await;
    server.owner(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let created = bob
        .iq(
            "set",
            Some("spaces.rawkode.chat"),
            "space-create",
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("create", NS_PUBSUB)
                        .attr(attr!("node"), "crew")
                        .build(),
                )
                .build(),
        )
        .await;
    assert_eq!(created.attr("type"), Some("result"), "{created:?}");
    assert_eq!(created.attr("from"), Some("spaces.rawkode.chat"));

    let mut carol = server.tenant_client("carol", "phone").await;
    let subscribed = carol
        .iq(
            "set",
            Some("spaces.rawkode.chat"),
            "space-sub",
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("subscribe", NS_PUBSUB)
                        .attr(attr!("node"), "crew")
                        .attr(attr!("jid"), "carol@rawkode.chat")
                        .build(),
                )
                .build(),
        )
        .await;
    assert_eq!(subscribed.attr("type"), Some("result"), "{subscribed:?}");
    let told = bob
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message"
                && stanza.attr("from") == Some("spaces.rawkode.chat")
                && String::from(stanza).contains("carol@rawkode.chat")
        })
        .await;
    assert!(told.is_some(), "the owner is told of the subscription");

    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    let guest = alice
        .iq(
            "set",
            Some("spaces.rawkode.chat"),
            "space-alice",
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("subscribe", NS_PUBSUB)
                        .attr(attr!("node"), "crew")
                        .attr(attr!("jid"), "alice@example.com")
                        .build(),
                )
                .build(),
        )
        .await;
    assert_eq!(guest.attr("type"), Some("result"), "{guest:?}");
    let subscription = guest
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("subscription", NS_PUBSUB))
        .expect("the guest's subscription");
    assert_eq!(subscription.attr("jid"), Some("alice@example.com"));
}

/// A post to the non-default tenant's community feed is stamped with the
/// author's own address at that tenant.
#[tokio::test]
async fn a_community_post_carries_its_authors_tenant_address() {
    let server = Server::start().await;
    let community: jid::BareJid = "community.rawkode.chat".parse().expect("community JID");
    let storage = &server.state.deps.protocol.pubsub_storage;
    storage
        .get_or_create_node(&community, PUBSUB_NODE_FEED)
        .await
        .expect("feed node");
    storage
        .update_node_config(&community, PUBSUB_NODE_FEED, &NodeConfig::community_feed())
        .await
        .expect("feed configuration");

    let mut bob = server.tenant_client("bob", "desk").await;
    let published = bob
        .iq(
            "set",
            Some("community.rawkode.chat"),
            "post",
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("publish", NS_PUBSUB)
                        .attr(attr!("node"), PUBSUB_NODE_FEED)
                        .append(
                            Element::builder("item", NS_PUBSUB)
                                .attr(attr!("id"), "first-post")
                                .append(feed_entry("first-post", "bob@rawkode.chat"))
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    let items = bob
        .iq(
            "get",
            Some("community.rawkode.chat"),
            "post-items",
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("items", NS_PUBSUB)
                        .attr(attr!("node"), PUBSUB_NODE_FEED)
                        .build(),
                )
                .build(),
        )
        .await;
    let item = items
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
        .and_then(|items| {
            items
                .children()
                .find(|item| item.attr("id") == Some("first-post"))
        })
        .unwrap_or_else(|| panic!("the post: {items:?}"));
    assert_eq!(item.attr("publisher"), Some("bob@rawkode.chat"), "{item:?}");
}

/// A XEP-0472 post by `author`.
fn feed_entry(id: &str, author: &str) -> Element {
    let atom = |name: &str, text: &str| {
        Element::builder(name, NS_ATOM)
            .append(text.to_owned())
            .build()
    };
    let tag = ["tag:rawkode.chat,2026:", id].concat();
    let uri = ["xmpp:", author].concat();
    Element::builder("entry", NS_ATOM)
        .append(
            Element::builder("title", NS_ATOM)
                .attr(attr!("type"), "text")
                .append("hello")
                .build(),
        )
        .append(atom("id", &tag))
        .append(atom("published", "2026-06-17T12:00:00Z"))
        .append(atom("updated", "2026-06-17T12:00:00Z"))
        .append(
            Element::builder("content", NS_ATOM)
                .attr(attr!("type"), "text")
                .append("hello from rawkode.chat")
                .build(),
        )
        .append(
            Element::builder("author", NS_ATOM)
                .append(atom("uri", &uri))
                .build(),
        )
        .build()
}

/// A session of the non-default tenant that resumes after its connection
/// dropped receives what arrived meanwhile, and stays its tenant's.
#[tokio::test]
async fn a_tenant_session_resumes_after_reconnecting() {
    let server = Server::start().await;
    server.register(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    bob.send(
        Element::builder("enable", NS_SM)
            .attr(attr!("resume"), "true")
            .build(),
    )
    .await;
    let enabled = bob
        .receives(ARRIVES, |stanza| stanza.is("enabled", NS_SM))
        .await
        .expect("stream management enabled");
    let previd = enabled.attr("id").expect("a resumption id").to_owned();
    bob.presence().await;
    drop(bob);

    let mut carol = server.tenant_client("carol", "phone").await;
    carol.presence().await;
    // Wait until the session is detached and resumable before sending.
    tokio::time::sleep(Duration::from_millis(500)).await;
    carol
        .message("bob@rawkode.chat/desk", "chat", "while-away", "while away")
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut ws = WsXmppClient::connect_with_host(&server.url, TENANT_HOST)
        .await
        .expect("connect");
    ws.authenticate(TENANT, "bob", PASSWORD)
        .await
        .expect("authenticate");
    let mut resumed = Client(ws);
    resumed
        .send(
            Element::builder("resume", NS_SM)
                .attr(attr!("previd"), previd.as_str())
                .attr(attr!("h"), "0")
                .build(),
        )
        .await;
    let answer = resumed
        .receives(ARRIVES, |stanza| {
            stanza.is("resumed", NS_SM) || stanza.is("failed", NS_SM)
        })
        .await
        .expect("an answer to the resume");
    assert!(answer.is("resumed", NS_SM), "{answer:?}");
    resumed
        .receives_body("while away")
        .await
        .expect("the message that arrived meanwhile");
    let own = resumed
        .iq("get", Some(TENANT), "after-resume", query(NS_DISCO_INFO))
        .await;
    assert_eq!(own.attr("type"), Some("result"), "{own:?}");
    assert_eq!(own.attr("from"), Some(TENANT), "{own:?}");
}

/// The startup reconciliation of local accounts keeps a contact that is
/// an account of another tenant of the process.
#[tokio::test]
async fn reconciliation_keeps_contacts_at_other_tenants() {
    let server = Server::start().await;
    server.register("example.com", "alice").await;
    server.register(TENANT, "bob").await;
    // Contacts an earlier deployment recorded: an account of the other
    // tenant each way, and a name no tenant has registered.
    for (owner, contact) in [
        ("bob@rawkode.chat", "alice@example.com"),
        ("alice@example.com", "bob@rawkode.chat"),
        ("bob@rawkode.chat", "nobody@example.com"),
    ] {
        server
            .state
            .deps
            .app_state
            .db_pool
            .global_actor()
            .ask(DbExecute {
                sql: "INSERT INTO roster_items (user_jid, contact_jid) VALUES (?, ?)".to_owned(),
                params: vec![owner.into(), contact.into()],
            })
            .await
            .expect("seed a roster item");
    }

    waddle_server::test_support::reconcile_local_accounts(&server.state)
        .await
        .expect("reconciliation");

    let contacts = |roster: &Element| -> Vec<String> {
        roster
            .get_child("query", NS_ROSTER)
            .map(|query| {
                query
                    .children()
                    .filter_map(|item| item.attr("jid").map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut bob = server.tenant_client("bob", "desk").await;
    let roster = bob.iq("get", None, "roster-bob", query(NS_ROSTER)).await;
    assert_eq!(
        contacts(&roster),
        vec!["alice@example.com".to_owned()],
        "the other tenant's account stays, the unknown name goes: {roster:?}"
    );
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    let roster = alice
        .iq("get", None, "roster-alice", query(NS_ROSTER))
        .await;
    assert_eq!(
        contacts(&roster),
        vec!["bob@rawkode.chat".to_owned()],
        "{roster:?}"
    );
}

/// An account of another tenant is reached as an account of a remote server
/// is: its stanzas are offered to the remote route (in production the S2S
/// router, which carries them over its in-process loopback). Another
/// tenant's server domain, rooms, Spaces and other services are answered
/// in-process and never offered to it.
#[tokio::test]
async fn only_accounts_of_another_tenant_are_offered_to_the_remote_route() {
    let route = Arc::new(RecordingRoute::default());
    let server = Server::start_with_route(Some(Arc::clone(&route) as Arc<dyn RemoteRoute>)).await;
    server.owner(TENANT, "bob").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let own = bob.join(ROOM, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;

    for (id, to, payload) in [
        ("o-items", TENANT_MUC, query(NS_DISCO_ITEMS)),
        ("o-room", ROOM, query(NS_DISCO_INFO)),
        ("o-spaces", "spaces.rawkode.chat", query(NS_DISCO_ITEMS)),
        ("o-upload", "upload.rawkode.chat", query(NS_DISCO_INFO)),
        ("o-account", "bob@rawkode.chat", query(NS_DISCO_INFO)),
    ] {
        let answer = alice.iq("get", Some(to), id, payload).await;
        assert_eq!(
            error_condition(&answer).as_deref(),
            guest_answer(to),
            "{to}: {answer:?}"
        );
    }
    alice
        .message("bob@rawkode.chat", "chat", "o-dm", "hello bob")
        .await;
    alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("id") == Some("o-dm")
        })
        .await
        .expect("the message is refused");
    alice
        .send(
            Element::builder("presence", "jabber:client")
                .attr(attr!("to"), "bob@rawkode.chat")
                .attr(attr!("type"), "subscribe")
                .build(),
        )
        .await;
    alice
        .send(
            Element::builder("presence", "jabber:client")
                .attr(attr!("to"), ROOM)
                .build(),
        )
        .await;
    // Bob's own stanzas for the default tenant are refused the same way.
    bob.message("alice@example.com", "chat", "o-back", "hello alice")
        .await;
    bob.receives(ARRIVES, |stanza| {
        stanza.name() == "message" && stanza.attr("id") == Some("o-back")
    })
    .await
    .expect("the message is refused");

    // The control: a domain no tenant serves is the route's.
    alice
        .message("carol@remote.test", "chat", "o-remote", "hello remote")
        .await;
    alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("id") == Some("o-remote")
        })
        .await
        .expect("the message is refused");
    let offered = route.offered();
    for domain in ["rawkode.chat", "example.com", "remote.test"] {
        assert!(
            offered.iter().any(|offered| offered == domain),
            "{domain} is offered: {offered:?}"
        );
    }
    for served in [TENANT_MUC, "spaces.rawkode.chat", "upload.rawkode.chat"] {
        assert!(
            !offered.iter().any(|offered| offered == served),
            "{served} is answered in-process, never offered: {offered:?}"
        );
    }
}

/// A session of a tenant a reload removed is never served as the default
/// tenant: its stream is ended with `<host-gone/>` (RFC 6120 §4.9.3.6), so
/// nothing it sends reaches an account of another tenant in-process or is
/// offered to the remote route.
#[tokio::test]
async fn a_removed_tenants_session_is_not_served_as_the_default_tenant() {
    let route = Arc::new(RecordingRoute::default());
    let server = Server::start_with_route(Some(Arc::clone(&route) as Arc<dyn RemoteRoute>)).await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;

    reload_tenants(
        &server.state,
        &[
            tenant("example.com", "example.com"),
            tenant("other.test", "other.test"),
        ],
    );

    // Sent after the reload; the stream may already be closing.
    let dm = Element::builder("message", "jabber:client")
        .attr(attr!("to"), "alice@example.com")
        .attr(attr!("type"), "chat")
        .attr(attr!("id"), "gone-dm")
        .append(
            Element::builder("body", "jabber:client")
                .append("still there?")
                .build(),
        )
        .build();
    let _ = bob.0.send(&String::from(&dm)).await;
    let ended = bob
        .receives(ARRIVES, |stanza| {
            stanza.is("error", "http://etherx.jabber.org/streams")
        })
        .await
        .expect("the removed tenant's stream is ended");
    assert!(
        ended.has_child("host-gone", "urn:ietf:params:xml:ns:xmpp-streams"),
        "{ended:?}"
    );
    let leaked = alice.receives(QUIET, |stanza| body(stanza).is_some()).await;
    assert!(leaked.is_none(), "nothing reaches alice: {leaked:?}");
    assert!(route.offered().is_empty(), "{:?}", route.offered());
}

/// A roster row that names an account of another tenant of the process
/// does not make that account a local contact: presence is not delivered
/// across tenants in-process, whatever an earlier deployment recorded.
#[tokio::test]
async fn a_cross_tenant_roster_row_is_not_delivered_to() {
    let server = Server::start().await;
    server.register("example.com", "alice").await;
    let mut bob = server.tenant_client("bob", "desk").await;
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    // What an earlier deployment recorded: bob's presence goes to alice.
    server
        .state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .ask(DbExecute {
            sql: "INSERT INTO roster_items (user_jid, contact_jid, subscription) \
                  VALUES (?, ?, 'both')"
                .to_owned(),
            params: vec!["bob@rawkode.chat".into(), "alice@example.com".into()],
        })
        .await
        .expect("seed a roster item");

    bob.presence().await;
    let leaked = alice
        .receives(QUIET, |stanza| {
            stanza.name() == "presence" && stanza.attr("from") == Some("bob@rawkode.chat/desk")
        })
        .await;
    assert!(
        leaked.is_none(),
        "bob's presence stays in his tenant: {leaked:?}"
    );
}
