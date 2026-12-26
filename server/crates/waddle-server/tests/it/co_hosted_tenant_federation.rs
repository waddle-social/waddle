//! Tenants of one server process as each other's remote servers: an account
//! of one tenant reaches the server domain, the Spaces service and the rooms
//! of another exactly as an account of an independent server would over S2S,
//! with no peer list (`server::routes::websocket::co_hosted`; ADR-0020 D8 and
//! D10 at the effect boundary, ADR-0021 tenant isolation; XEP-0030, XEP-0045,
//! XEP-0060 and XEP-0503).
//!
//! The server hosts three tenants, none of which lists a federation peer:
//! `example.com` (the default tenant, MUC service `muc.example.com`),
//! `rawkode.chat` (served at `waddle.rawkode.chat`) and `stranger.test`.
//! Every client connects to the one WebSocket endpoint and is routed to its
//! tenant by the HTTP `Host` of its upgrade.
//!
//! The server domain answers discovery and ping and lists the services it
//! offers, the Spaces service lists its public Spaces, and
//! `rawkode@rawkode.chat` enters a room of `example.com` under its own
//! address, is seen by the room's occupants, and sends and receives the
//! room's messages. Nothing opts a room or a Space in to other servers:
//! standard XEP-0045 and XEP-0060 rules decide it as for any remote
//! occupant. A public room is listed and a hidden one is not, though it is
//! joined by its address; a ban and a members-only room keep the guest
//! out, a group conversation is never reached, and the guest never gains
//! moderation. Every other service is refused and no account of the host
//! tenant is reached.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

// Only its router wiring is used here.
#[allow(dead_code, unused_imports)]
#[path = "s2s_inbound_muc_support/mod.rs"]
mod s2s_inbound_muc_support;

use std::sync::Arc;
use std::time::Duration;

use minidom::Element;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    make_deployment_owner, router, seed_local_account, websocket_state_with_tenants_running_router,
    WebSocketState,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::xep::xep0372::{build_reference_element, is_reference_element, Reference};
use waddle_xmpp::xep::xep0513::{
    build_mention_markup, is_mention_markup, ExplicitMention, DEFAULT_MENTIONS_COUNT,
};

const ROOM: &str = "lounge@muc.example.com";
const GUEST: &str = "rawkode@rawkode.chat/web";
const GUEST_ACCOUNT: &str = "rawkode@rawkode.chat";
/// The guest is seated under its bare JID, whatever nick it asks for.
const GUEST_OCCUPANT: &str = "lounge@muc.example.com/rawkode@rawkode.chat";
const OWNER_OCCUPANT: &str = "lounge@muc.example.com/alice";
const PASSWORD: &str = "correct horse battery staple";
const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
const HOME_FEDERATION_FEATURE: &str = "urn:waddle:s2s:0";

/// How long a case waits for something that should arrive.
pub(crate) const ARRIVES: Duration = Duration::from_secs(10);
/// How long a case waits before concluding that nothing arrives.
pub(crate) const QUIET: Duration = Duration::from_secs(1);

pub(crate) fn tenant(tenant_id: &str, host: &str) -> TenantManifestSpec {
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
pub(crate) struct Server {
    pub(crate) state: Arc<WebSocketState>,
    pub(crate) url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub(crate) async fn start(manifests: &[TenantManifestSpec]) -> Self {
        // The production remote route: the S2S router, whose loopback
        // carries the traffic between the process's tenants.
        let config = s2s_inbound_muc_support::Wiring::new(|_| {}).await.config;
        let (state, _router) = websocket_state_with_tenants_running_router(manifests, config).await;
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

    /// Three tenants, none of which lists a federation peer.
    pub(crate) async fn hosting() -> Self {
        Self::start(&[
            tenant("example.com", "example.com"),
            tenant("rawkode.chat", "waddle.rawkode.chat"),
            tenant("stranger.test", "stranger.test"),
        ])
        .await
    }

    /// An authenticated client of `localpart@domain`, reached at `host`.
    pub(crate) async fn client(
        &self,
        host: &str,
        domain: &str,
        localpart: &str,
        resource: &str,
    ) -> Client {
        self.connect(host, domain, localpart, resource)
            .await
            .expect("authenticated client")
    }

    /// [`Self::client`], or the error a refused bind answered with.
    pub(crate) async fn connect(
        &self,
        host: &str,
        domain: &str,
        localpart: &str,
        resource: &str,
    ) -> Result<Client, String> {
        if domain == self.state.deps.auth_state.xmpp_domain {
            seed_local_account(&self.state, localpart).await;
        }
        // The account is registered on its own tenant's database (ADR-0022).
        let _ = NativeUserStore::new(account_db(&self.state, domain).global_actor().clone())
            .register(RegisterRequest {
                username: localpart.to_owned(),
                domain: domain.to_owned(),
                password: PASSWORD.to_owned(),
                email: None,
            })
            .await;
        WsXmppClient::connect_and_auth_with_host(
            &self.url, host, domain, localpart, PASSWORD, resource,
        )
        .await
        .map(Client)
    }

    /// `alice@example.com/desk`, an owner of the deployment, who creates
    /// [`ROOM`], public in service discovery or hidden (XEP-0045
    /// `muc#roomconfig_publicroom`).
    async fn room_owner(&self, public: bool) -> Client {
        make_deployment_owner(&self.state, "alice").await;
        let mut alice = self
            .client("example.com", "example.com", "alice", "desk")
            .await;
        let own = alice.join(ROOM, "alice").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let answer = alice.set(ROOM, "config", public_form(public)).await;
        assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
        alice
    }

    async fn guest(&self) -> Client {
        self.client("waddle.rawkode.chat", "rawkode.chat", "rawkode", "web")
            .await
    }
}

/// The database holding the accounts of the tenant whose account domain is
/// `domain`: its runtime's, or the deployment's for a domain no tenant of the
/// server has a runtime for.
pub(crate) fn account_db(
    state: &WebSocketState,
    domain: &str,
) -> Arc<waddle_server::db::DatabasePool> {
    let app = &state.deps.app_state;
    app.tenant_resolver
        .tenant_for_account_domain(domain)
        .and_then(|tenant| app.tenant_runtime(&tenant.tenant_id))
        .map_or_else(
            || Arc::clone(&app.db_pool),
            |runtime| Arc::clone(&runtime.db),
        )
}

pub(crate) struct Client(pub(crate) WsXmppClient);

impl Client {
    pub(crate) async fn send(&mut self, stanza: Element) {
        self.0
            .send(&String::from(&stanza))
            .await
            .expect("send stanza");
    }

    /// The next stanza within `budget` that `found` accepts.
    pub(crate) async fn receives(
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

    /// Send a join of `room` as `nick`, and return the room's answer: its
    /// refusal from that occupant address, or the joiner's own presence
    /// (status 110), from the nick the room seated it under.
    pub(crate) async fn join(&mut self, room: &str, nick: &str) -> Element {
        let occupant = [room, "/", nick].concat();
        let occupants = [room, "/"].concat();
        self.send(
            Element::builder("presence", "jabber:client")
                .attr(attr!("to"), occupant.as_str())
                .append(Element::builder("x", NS_MUC).build())
                .build(),
        )
        .await;
        let presence = self
            .receives(ARRIVES, |stanza| {
                stanza.name() == "presence"
                    && (stanza.attr("from") == Some(occupant.as_str())
                        && stanza.attr("type") == Some("error")
                        || stanza
                            .attr("from")
                            .is_some_and(|from| from.starts_with(occupants.as_str()))
                            && statuses(stanza).contains(&"110".to_owned()))
            })
            .await
            .expect("an answer to the join");
        if statuses(&presence).contains(&"201".to_owned()) {
            waddle_ws_test_support::iq::unlock_created_room(&mut self.0, room).await;
        }
        presence
    }

    async fn groupchat(&mut self, room: &str, id: &str, text: &str) {
        self.send(
            Element::builder("message", "jabber:client")
                .attr(attr!("to"), room)
                .attr(attr!("type"), "groupchat")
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

    pub(crate) async fn iq(
        &mut self,
        type_: &str,
        to: &str,
        id: &str,
        payload: Element,
    ) -> Element {
        self.send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), type_)
                .attr(attr!("id"), id)
                .attr(attr!("to"), to)
                .append(payload)
                .build(),
        )
        .await;
        self.receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some(id)
        })
        .await
        .expect("the answer to the request")
    }

    async fn set(&mut self, to: &str, id: &str, payload: Element) -> Element {
        self.iq("set", to, id, payload).await
    }

    async fn get(&mut self, to: &str, id: &str, payload: Element) -> Element {
        self.iq("get", to, id, payload).await
    }
}

pub(crate) fn statuses(presence: &Element) -> Vec<String> {
    presence
        .children()
        .filter(|child| child.is("x", NS_MUC_USER))
        .flat_map(Element::children)
        .filter(|child| child.name() == "status")
        .filter_map(|status| status.attr("code").map(str::to_owned))
        .collect()
}

/// The `muc#user` item of a presence: its role, affiliation and real JID.
fn item(presence: &Element) -> Option<(String, String, Option<String>)> {
    let item = presence
        .children()
        .filter(|child| child.is("x", NS_MUC_USER))
        .flat_map(Element::children)
        .find(|child| child.name() == "item")?;
    Some((
        item.attr("role")?.to_owned(),
        item.attr("affiliation")?.to_owned(),
        item.attr("jid").map(str::to_owned),
    ))
}

pub(crate) fn error_condition(stanza: &Element) -> Option<String> {
    let error = stanza.children().find(|child| child.name() == "error")?;
    error
        .children()
        .find(|child| child.ns() == NS_STANZAS && child.name() != "text")
        .map(|condition| condition.name().to_owned())
}

fn body(message: &Element) -> Option<String> {
    message
        .children()
        .find(|child| child.name() == "body")
        .map(Element::text)
}

pub(crate) fn owner_form(fields: &[(&str, &str)]) -> Element {
    let field = |var: &str, type_: Option<&str>, value: &str| {
        let mut field = Element::builder("field", "jabber:x:data").attr(attr!("var"), var);
        if let Some(type_) = type_ {
            field = field.attr(attr!("type"), type_);
        }
        field
            .append(
                Element::builder("value", "jabber:x:data")
                    .append(value)
                    .build(),
            )
            .build()
    };
    let mut form = Element::builder("x", "jabber:x:data")
        .attr(attr!("type"), "submit")
        .append(field(
            "FORM_TYPE",
            Some("hidden"),
            "http://jabber.org/protocol/muc#roomconfig",
        ));
    for (var, value) in fields {
        form = form.append(field(var, None, value));
    }
    Element::builder("query", NS_MUC_OWNER)
        .append(form.build())
        .build()
}

/// An owner's configuration submission that makes the room public in
/// service discovery or hidden (XEP-0045 `muc#roomconfig_publicroom`).
fn public_form(public: bool) -> Element {
    owner_form(&[("muc#roomconfig_publicroom", if public { "1" } else { "0" })])
}

fn affiliation(jid: &str, affiliation: &str) -> Element {
    Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attr!("jid"), jid)
                .attr(attr!("affiliation"), affiliation)
                .build(),
        )
        .build()
}

pub(crate) fn disco_info() -> Element {
    Element::builder("query", NS_DISCO_INFO).build()
}

pub(crate) fn disco_items() -> Element {
    Element::builder("query", NS_DISCO_ITEMS).build()
}

pub(crate) fn item_jids(result: &Element) -> Vec<String> {
    result
        .children()
        .filter(|child| child.is("query", NS_DISCO_ITEMS))
        .flat_map(Element::children)
        .filter(|child| child.name() == "item")
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

pub(crate) fn features(result: &Element) -> Vec<String> {
    result
        .children()
        .filter(|child| child.is("query", NS_DISCO_INFO))
        .flat_map(Element::children)
        .filter(|child| child.name() == "feature")
        .filter_map(|feature| feature.attr("var").map(str::to_owned))
        .collect()
}

/// The guest joined [`ROOM`], which `alice` owns: its own presence.
async fn guest_in_room(server: &Server, alice: &mut Client) -> (Client, Element) {
    let mut guest = server.guest().await;
    let own = guest.join(ROOM, "rawkode").await;
    assert_eq!(own.attr("type"), None, "the guest enters: {own:?}");
    // The owner is told of the guest under its real address.
    let seen = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence" && stanza.attr("from") == Some(GUEST_OCCUPANT)
        })
        .await
        .expect("the guest's presence for the owner");
    assert_eq!(seen.attr("type"), None, "{seen:?}");
    (guest, own)
}

#[tokio::test]
async fn a_guest_joins_a_public_room_under_its_own_address_with_no_opt_in() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let mut guest = server.guest().await;
    let own = guest.join(ROOM, "rawkode").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    // XEP-0045 §7.2.9: an account of another domain is seated under its
    // bare JID, which the room says it assigned with status 210.
    assert_eq!(own.attr("from"), Some(GUEST_OCCUPANT), "{own:?}");
    assert!(statuses(&own).contains(&"110".to_owned()), "{own:?}");
    assert!(statuses(&own).contains(&"210".to_owned()), "{own:?}");
    // XEP-0045 §7.2.2: a participant with no affiliation: the guest's home
    // is never a trusted home, so it holds no standing of the room's tenant.
    let (role, affiliation, _) = item(&own).expect("the guest's item");
    assert_eq!(
        (role.as_str(), affiliation.as_str()),
        ("participant", "none")
    );
    // The owner sees the guest's real bare JID, the identity of its home.
    let seen = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence" && stanza.attr("from") == Some(GUEST_OCCUPANT)
        })
        .await
        .expect("the guest's presence for the owner");
    let (_, _, real) = item(&seen).expect("the guest's item for the owner");
    assert_eq!(
        real.as_deref()
            .map(|real| real.split('/').next().unwrap_or(real)),
        Some(GUEST_ACCOUNT),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_guest_that_asks_for_its_bare_jid_is_told_no_nick_was_assigned() {
    let server = Server::hosting().await;
    let _alice = server.room_owner(true).await;
    let mut guest = server.guest().await;
    let own = guest.join(ROOM, GUEST_ACCOUNT).await;
    assert_eq!(own.attr("from"), Some(GUEST_OCCUPANT), "{own:?}");
    assert!(statuses(&own).contains(&"110".to_owned()), "{own:?}");
    assert!(!statuses(&own).contains(&"210".to_owned()), "{own:?}");
}

#[tokio::test]
async fn a_guest_and_a_host_account_of_the_same_name_both_enter() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    // `rawkode@example.com` holds the nick `rawkode` first.
    let mut host = server
        .client("example.com", "example.com", "rawkode", "desk")
        .await;
    let own = host.join(ROOM, "rawkode").await;
    assert_eq!(
        own.attr("from"),
        Some("lounge@muc.example.com/rawkode"),
        "{own:?}"
    );
    assert!(!statuses(&own).contains(&"210".to_owned()), "{own:?}");
    let (_guest, guest_own) = guest_in_room(&server, &mut alice).await;
    assert_eq!(
        guest_own.attr("from"),
        Some(GUEST_OCCUPANT),
        "{guest_own:?}"
    );
    // A second session of the guest's account shares its nick.
    let mut phone = server
        .client("waddle.rawkode.chat", "rawkode.chat", "rawkode", "phone")
        .await;
    let phone_own = phone.join(ROOM, "rawkode").await;
    assert_eq!(
        phone_own.attr("from"),
        Some(GUEST_OCCUPANT),
        "{phone_own:?}"
    );
    assert!(
        statuses(&phone_own).contains(&"210".to_owned()),
        "{phone_own:?}"
    );
}

/// An attachment as the Android and web clients post it: an empty body and
/// a XEP-0447 `file-sharing` whose source is `target`.
fn attachment(room: &str, id: &str, target: &str) -> Element {
    Element::builder("message", "jabber:client")
        .attr(attr!("to"), room)
        .attr(attr!("type"), "groupchat")
        .attr(attr!("id"), id)
        .append(
            Element::builder("file-sharing", "urn:xmpp:sfs:0")
                .append(
                    Element::builder("file", "urn:xmpp:file:metadata:0")
                        .append(
                            Element::builder("media-type", "urn:xmpp:file:metadata:0")
                                .append("image/png")
                                .build(),
                        )
                        .append(
                            Element::builder("name", "urn:xmpp:file:metadata:0")
                                .append("shot.png")
                                .build(),
                        )
                        .build(),
                )
                .append(
                    Element::builder("sources", "urn:xmpp:sfs:0")
                        .append(
                            Element::builder("url-data", "http://jabber.org/protocol/url-data")
                                .attr(attr!("target"), target)
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build()
}

#[tokio::test]
async fn a_guests_attachment_reaches_the_room_over_https_only() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;

    guest
        .send(attachment(
            ROOM,
            "plain",
            "http://waddle.rawkode.chat/api/upload/x/shot.png",
        ))
        .await;
    assert!(
        alice
            .receives(QUIET, |stanza| {
                stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
            })
            .await
            .is_none(),
        "a source that is not https is not relayed"
    );

    guest
        .send(attachment(
            ROOM,
            "secure",
            "https://waddle.rawkode.chat/api/upload/x/shot.png",
        ))
        .await;
    let at_owner = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
        })
        .await
        .expect("the guest's attachment at the owner");
    assert!(
        at_owner
            .children()
            .any(|child| child.is("file-sharing", "urn:xmpp:sfs:0")),
        "{at_owner:?}"
    );
}

#[tokio::test]
async fn xep0372_guest_mentions_only_present_accounts_within_the_limit() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    let alice_ref = Reference::mention_at(2, 8, "xmpp:alice@example.com");
    let cases = [
        (
            "personal",
            vec![
                alice_ref.clone(),
                Reference::mention_at(9, 13, "xmpp:bob@example.com"),
                Reference::mention_at(9, 15, "xmpp:alice@example.com"),
                Reference::mention_at(9, 13, "xmpp:alice@example.com/web"),
                Reference::data("https://example.com"),
            ],
            vec![build_reference_element(&alice_ref)],
        ),
        ("quiet", vec![alice_ref.clone()], vec![]),
        (
            "over-limit",
            vec![alice_ref; DEFAULT_MENTIONS_COUNT as usize + 1],
            vec![],
        ),
    ];
    for (id, references, expected) in cases {
        let mut explicit = ExplicitMention::channel();
        if id == "quiet" {
            explicit = ExplicitMention::jid("alice@example.com".parse().expect("account"));
            explicit.noping = true;
        }
        guest
            .send(
                Element::builder("message", "jabber:client")
                    .attr(attr!("to"), ROOM)
                    .attr(attr!("type"), "groupchat")
                    .attr(attr!("id"), id)
                    .append(
                        Element::builder("body", "jabber:client")
                            .append("👋 @alice @bob")
                            .build(),
                    )
                    .append(build_mention_markup(&explicit))
                    .append_all(references.iter().map(build_reference_element))
                    .build(),
            )
            .await;
        let seen = alice
            .receives(ARRIVES, |stanza| {
                stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
            })
            .await
            .expect("guest message");
        assert!(!seen.children().any(is_mention_markup));
        let kept: Vec<_> = seen
            .children()
            .filter(|child| is_reference_element(child))
            .cloned()
            .collect();
        assert_eq!(kept, expected, "{id}");
    }
}

#[tokio::test]
async fn messages_flow_both_ways_between_a_guest_and_the_room() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;

    guest
        .groupchat(ROOM, "from-guest", "hello from rawkode.chat")
        .await;
    let at_owner = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
        })
        .await
        .expect("the guest's message at the owner");
    assert_eq!(body(&at_owner).as_deref(), Some("hello from rawkode.chat"));
    // The guest receives its own message from the room once (XEP-0045 §7.4).
    let reflected = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
        })
        .await
        .expect("the guest's reflected message");
    assert_eq!(reflected.attr("type"), Some("groupchat"), "{reflected:?}");
    assert!(
        guest
            .receives(QUIET, |stanza| {
                stanza.name() == "message" && stanza.attr("from") == Some(GUEST_OCCUPANT)
            })
            .await
            .is_none(),
        "the guest's message is reflected once"
    );

    alice.groupchat(ROOM, "from-owner", "welcome").await;
    let at_guest = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(OWNER_OCCUPANT)
        })
        .await
        .expect("the owner's message at the guest");
    assert_eq!(body(&at_guest).as_deref(), Some("welcome"));
    assert_eq!(at_guest.attr("to"), Some(GUEST));
}

/// XEP-0045 §6.3: a hidden room is not listed to the guest, but is joined
/// by its address as a local account joins it; a guest creates no room.
#[tokio::test]
async fn a_hidden_room_is_not_listed_but_is_joined_by_its_address() {
    let server = Server::hosting().await;
    let _alice = server.room_owner(false).await;
    let mut guest = server.guest().await;
    let listed = guest
        .get("muc.example.com", "hidden-items", disco_items())
        .await;
    assert_eq!(listed.attr("type"), Some("result"), "{listed:?}");
    assert!(item_jids(&listed).is_empty(), "{listed:?}");
    let own = guest.join(ROOM, "rawkode").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    // A guest creates no room of another tenant.
    let mut guest_b = server.guest().await;
    let missing = guest_b.join("nowhere@muc.example.com", "rawkode").await;
    assert_eq!(
        error_condition(&missing).as_deref(),
        Some("item-not-found"),
        "{missing:?}"
    );
}

/// A group conversation of the host tenant's accounts is never reached by
/// a guest: it is not listed, and its join is answered as one to a room
/// that does not exist.
#[tokio::test]
async fn a_group_conversation_is_never_reached_by_a_guest() {
    let server = Server::hosting().await;
    let now = chrono::Utc::now().to_rfc3339();
    server
        .state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .ask(waddle_server::db::actor::DbExecute {
            sql: "INSERT INTO channels (tenant_id, id, name, description, channel_type, position, \
                  is_default, pin_permission, members_only, public_room, created_at, \
                  updated_at) VALUES (?, ?, ?, NULL, 'group-dm', 0, 0, 'anyone', 1, 1, ?, ?)"
                .to_owned(),
            params: vec![
                "example.com".into(),
                "conversation".into(),
                "conversation".into(),
                now.clone().into(),
                now.into(),
            ],
        })
        .await
        .expect("the group conversation's catalog row");
    let mut guest = server.guest().await;
    let listed = guest
        .get("muc.example.com", "dm-items", disco_items())
        .await;
    assert!(
        !item_jids(&listed).contains(&"conversation@muc.example.com".to_owned()),
        "{listed:?}"
    );
    let refused = guest.join("conversation@muc.example.com", "rawkode").await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("item-not-found"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn tenants_need_no_peers_to_reach_one_another() {
    // No tenant lists a peer, and the third tenant reaches the public room
    // as the second does.
    let server = Server::hosting().await;
    let _alice = server.room_owner(true).await;
    let mut eve = server
        .client("stranger.test", "stranger.test", "eve", "laptop")
        .await;
    let own = eve.join(ROOM, "eve").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    assert_eq!(
        own.attr("from"),
        Some("lounge@muc.example.com/eve@stranger.test")
    );
}

#[tokio::test]
async fn another_tenants_server_domain_answers_as_to_a_remote_peer() {
    let server = Server::hosting().await;
    let _alice = server.room_owner(true).await;
    let mut guest = server.guest().await;

    let info = guest.get("example.com", "server-info", disco_info()).await;
    assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    assert_eq!(info.attr("from"), Some("example.com"));
    let query = info
        .children()
        .find(|child| child.is("query", NS_DISCO_INFO))
        .expect("the disco#info payload");
    assert!(
        query.children().any(|child| child.name() == "identity"
            && child.attr("category") == Some("server")
            && child.attr("type") == Some("im")),
        "{info:?}"
    );
    assert!(
        features(&info).contains(&NS_DISCO_INFO.to_owned()),
        "{info:?}"
    );
    // A remote peer learns no more than the one feature it can rely on.
    assert!(
        !features(&info).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{info:?}"
    );

    // XEP-0030 §4: the services the server offers remote askers.
    let items = guest
        .get("example.com", "server-items", disco_items())
        .await;
    assert_eq!(items.attr("type"), Some("result"), "{items:?}");
    let listed = item_jids(&items);
    assert!(listed.contains(&"muc.example.com".to_owned()), "{listed:?}");
    assert!(
        listed.contains(&"spaces.example.com".to_owned()),
        "{listed:?}"
    );
    assert!(
        !listed.iter().any(|jid| jid.starts_with("upload.")),
        "{listed:?}"
    );

    // The client's browse path: each listed service describes itself.
    for service in &listed {
        let described = guest
            .get(service, &format!("service-{service}"), disco_info())
            .await;
        assert_eq!(described.attr("type"), Some("result"), "{described:?}");
    }
    let muc = guest.get("muc.example.com", "muc-info", disco_info()).await;
    assert!(features(&muc).contains(&NS_MUC.to_owned()), "{muc:?}");

    // XEP-0199.
    let pong = guest
        .get(
            "example.com",
            "server-ping",
            Element::builder("ping", "urn:xmpp:ping").build(),
        )
        .await;
    assert_eq!(pong.attr("type"), Some("result"), "{pong:?}");

    // A node of the server domain does not exist for a remote asker.
    let node = guest
        .get(
            "example.com",
            "server-node",
            Element::builder("query", NS_DISCO_INFO)
                .attr(attr!("node"), "anything")
                .build(),
        )
        .await;
    assert_eq!(error_condition(&node).as_deref(), Some("item-not-found"));

    // Anything else of the server domain is refused.
    let refused = guest
        .set(
            "example.com",
            "server-set",
            Element::builder("query", "jabber:iq:private").build(),
        )
        .await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("service-unavailable"),
        "{refused:?}"
    );
}

/// A public Space of one tenant is listed to a guest of another with no
/// opt-in for other servers; a private Space the guest holds nothing in is
/// not.
#[tokio::test]
async fn another_tenants_spaces_service_lists_its_public_spaces() {
    use waddle_xmpp::pubsub::NodeConfig;

    let server = Server::hosting().await;
    let spaces: jid::BareJid = "spaces.example.com".parse().expect("spaces jid");
    let storage = &server.state.deps.protocol.pubsub_storage;
    for (node, config) in [
        ("open", NodeConfig::spaces_public()),
        ("closed", NodeConfig::spaces_private()),
    ] {
        storage
            .get_or_create_node(&spaces, node)
            .await
            .expect("the Space node");
        storage
            .update_node_config(&spaces, node, &config)
            .await
            .expect("the Space's configuration");
    }

    let mut guest = server.guest().await;
    let info = guest
        .get("spaces.example.com", "spaces-info", disco_info())
        .await;
    assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    assert_eq!(info.attr("from"), Some("spaces.example.com"));
    let items = guest
        .get("spaces.example.com", "spaces-items", disco_items())
        .await;
    assert_eq!(items.attr("type"), Some("result"), "{items:?}");
    let nodes: Vec<String> = items
        .children()
        .flat_map(Element::children)
        .filter(|child| child.name() == "item")
        .filter_map(|item| item.attr("node").map(str::to_owned))
        .collect();
    // A private Space the guest holds nothing in is not listed to it.
    assert_eq!(nodes, vec!["open".to_owned()], "{items:?}");
    let ping = guest
        .get(
            "spaces.example.com",
            "spaces-ping",
            Element::builder("ping", "urn:xmpp:ping").build(),
        )
        .await;
    assert_eq!(ping.attr("type"), Some("result"), "{ping:?}");

    // The other tenant's own accounts see all of it; this one is no
    // different from any remote server in what it is not told of.
    let closed = guest
        .get(
            "spaces.example.com",
            "closed-info",
            Element::builder("query", NS_DISCO_INFO)
                .attr(attr!("node"), "closed")
                .build(),
        )
        .await;
    assert_eq!(
        error_condition(&closed).as_deref(),
        Some("item-not-found"),
        "{closed:?}"
    );
}

#[tokio::test]
async fn other_services_and_account_requests_of_another_tenant_are_refused() {
    let server = Server::hosting().await;
    let _alice = server.room_owner(true).await;
    let mut guest = server.guest().await;
    // The upload service is not enabled for remote principals.
    let upload = guest
        .get("upload.example.com", "upload", disco_info())
        .await;
    assert_eq!(
        error_condition(&upload).as_deref(),
        Some("service-unavailable"),
        "{upload:?}"
    );
    // An account of the other tenant answers a vCard read as an account of
    // a remote server does (`service-unavailable` while it has no card),
    // and nothing else of it is reached.
    let vcard = guest
        .get(
            "alice@example.com",
            "vcard",
            Element::builder("vCard", "vcard-temp").build(),
        )
        .await;
    assert_eq!(
        error_condition(&vcard).as_deref(),
        Some("service-unavailable"),
        "{vcard:?}"
    );
    let roster = guest
        .get(
            "alice@example.com",
            "roster",
            Element::builder("query", "jabber:iq:roster").build(),
        )
        .await;
    assert_eq!(
        error_condition(&roster).as_deref(),
        Some("service-unavailable"),
        "{roster:?}"
    );
}

#[tokio::test]
async fn a_banned_guest_is_kept_out() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let banned = alice
        .set(ROOM, "ban", affiliation(GUEST_ACCOUNT, "outcast"))
        .await;
    assert_eq!(banned.attr("type"), Some("result"), "{banned:?}");
    let mut guest = server.guest().await;
    let refused = guest.join(ROOM, "rawkode").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(error_condition(&refused).as_deref(), Some("forbidden"));
}

#[tokio::test]
async fn a_banned_occupant_is_removed() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    let banned = alice
        .set(ROOM, "ban", affiliation(GUEST_ACCOUNT, "outcast"))
        .await;
    assert_eq!(banned.attr("type"), Some("result"), "{banned:?}");
    // XEP-0045 §9.1: the banned occupant is told with status 301.
    let removed = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some(GUEST_OCCUPANT)
                && stanza.attr("type") == Some("unavailable")
        })
        .await
        .expect("the guest's removal");
    assert!(
        statuses(&removed).contains(&"301".to_owned()),
        "{removed:?}"
    );
}

#[tokio::test]
async fn a_members_only_room_admits_only_its_member_guests() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let closed = alice
        .set(
            ROOM,
            "members-only",
            owner_form(&[("muc#roomconfig_membersonly", "1")]),
        )
        .await;
    assert_eq!(closed.attr("type"), Some("result"), "{closed:?}");
    let mut guest = server.guest().await;
    let refused = guest.join(ROOM, "rawkode").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("registration-required")
    );

    let granted = alice
        .set(ROOM, "member", affiliation(GUEST_ACCOUNT, "member"))
        .await;
    assert_eq!(granted.attr("type"), Some("result"), "{granted:?}");
    let own = guest.join(ROOM, "rawkode").await;
    assert_eq!(own.attr("type"), None, "a member guest enters: {own:?}");
    let (_, affiliation, _) = item(&own).expect("the guest's item");
    assert_eq!(affiliation, "member");
}

#[tokio::test]
async fn a_guest_is_never_given_moderation() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    // An owner or admin standing for an account whose home is not a trusted
    // home is refused, as for any remote principal (ADR-0020 D8).
    let refused = alice
        .set(ROOM, "admin", affiliation(GUEST_ACCOUNT, "admin"))
        .await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    let (mut guest, own) = guest_in_room(&server, &mut alice).await;
    let (role, _, _) = item(&own).expect("the guest's item");
    assert_ne!(role, "moderator");
    // The guest cannot administer the room.
    let kick = Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attr!("nick"), "alice")
                .attr(attr!("role"), "none")
                .build(),
        )
        .build();
    let answer = guest.set(ROOM, "kick", kick).await;
    assert_eq!(answer.attr("type"), Some("error"), "{answer:?}");
}

#[tokio::test]
async fn a_guest_messages_an_account_of_the_host_tenant_as_a_remote_sender_would() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;

    // The host tenant's accounts are another server's to the guest's home:
    // a chat message reaches them through the loopback as a remote
    // sender's does.
    let direct = Element::builder("message", "jabber:client")
        .attr(attr!("to"), "alice@example.com")
        .attr(attr!("type"), "chat")
        .attr(attr!("id"), "dm")
        .append(
            Element::builder("body", "jabber:client")
                .append("psst")
                .build(),
        )
        .build();
    guest.send(direct).await;
    assert!(
        alice
            .receives(ARRIVES, |stanza| body(stanza).as_deref() == Some("psst"))
            .await
            .is_some(),
        "the direct message reaches the host tenant's account"
    );
    // Its services other than the server domain, Spaces and rooms are
    // refused as to any remote server.
    let upload = guest
        .get("upload.example.com", "upload", disco_info())
        .await;
    assert_eq!(
        error_condition(&upload).as_deref(),
        Some("service-unavailable"),
        "{upload:?}"
    );
    // The public room itself answers.
    let room = guest.get(ROOM, "room-info", disco_info()).await;
    assert_eq!(room.attr("type"), Some("result"), "{room:?}");
    assert!(features(&room).contains(&NS_MUC.to_owned()), "{room:?}");
}

#[tokio::test]
async fn a_process_hosting_several_tenants_advertises_it_to_every_tenants_accounts() {
    let server = Server::hosting().await;
    let mut guest = server.guest().await;
    let home = guest.get("rawkode.chat", "home", disco_info()).await;
    assert!(
        features(&home).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{home:?}"
    );
    let mut eve = server
        .client("stranger.test", "stranger.test", "eve", "laptop")
        .await;
    let stranger = eve.get("stranger.test", "home", disco_info()).await;
    assert!(
        features(&stranger).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{stranger:?}"
    );

    // One tenant has no other to reach, and S2S is off.
    let alone = Server::start(&[]).await;
    let mut solo = alone
        .client("example.com", "example.com", "solo", "desk")
        .await;
    let home = solo.get("example.com", "home", disco_info()).await;
    assert!(
        !features(&home).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{home:?}"
    );
}

#[tokio::test]
async fn a_guest_that_disconnects_leaves_the_room() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (guest, _) = guest_in_room(&server, &mut alice).await;
    guest.0.close().await.expect("close the guest's stream");
    let left = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some(GUEST_OCCUPANT)
                && stanza.attr("type") == Some("unavailable")
        })
        .await;
    assert!(left.is_some(), "the owner is told that the guest left");
}

#[tokio::test]
async fn a_guest_reads_the_room_archive() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    alice.groupchat(ROOM, "earlier", "before you came").await;
    alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some("before you came")
        })
        .await
        .expect("the owner's own message");
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    let query = Element::builder("query", "urn:xmpp:mam:2")
        .attr(attr!("queryid"), "history")
        .build();
    guest
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "mam")
                .attr(attr!("to"), ROOM)
                .append(query)
                .build(),
        )
        .await;
    let result = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message"
                && stanza.attr("from") == Some(ROOM)
                && stanza
                    .children()
                    .any(|child| child.is("result", "urn:xmpp:mam:2"))
        })
        .await
        .expect("an archived message for the guest");
    assert!(
        String::from(&result).contains("before you came"),
        "{result:?}"
    );
}

/// A native client pages a room's archive newest first: a data form with only
/// its `FORM_TYPE` and an RSM `max` with an empty `before` (XEP-0059 §2.5),
/// then `before` the `first` the previous page named.
#[tokio::test]
async fn a_guest_pages_back_through_the_room_archive() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    for n in 0..3 {
        alice
            .groupchat(ROOM, &format!("m{n}"), &format!("message {n}"))
            .await;
        alice
            .receives(ARRIVES, |stanza| {
                stanza.name() == "message"
                    && body(stanza).as_deref() == Some(&format!("message {n}"))
            })
            .await
            .expect("the owner's own message");
    }
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    let page = |id: &str, before: &str| {
        let form = Element::builder("x", "jabber:x:data")
            .attr(attr!("type"), "submit")
            .append(
                Element::builder("field", "jabber:x:data")
                    .attr(attr!("var"), "FORM_TYPE")
                    .attr(attr!("type"), "hidden")
                    .append(
                        Element::builder("value", "jabber:x:data")
                            .append("urn:xmpp:mam:2")
                            .build(),
                    )
                    .build(),
            )
            .build();
        let set = Element::builder("set", "http://jabber.org/protocol/rsm")
            .append(
                Element::builder("max", "http://jabber.org/protocol/rsm")
                    .append("2")
                    .build(),
            )
            .append(
                Element::builder("before", "http://jabber.org/protocol/rsm")
                    .append(before)
                    .build(),
            )
            .build();
        Element::builder("iq", "jabber:client")
            .attr(attr!("type"), "set")
            .attr(attr!("id"), id.to_owned())
            .attr(attr!("to"), ROOM)
            .append(
                Element::builder("query", "urn:xmpp:mam:2")
                    .attr(attr!("queryid"), id.to_owned())
                    .append(form)
                    .append(set)
                    .build(),
            )
            .build()
    };
    guest.send(page("newest", "")).await;
    let fin = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some("newest")
        })
        .await
        .expect("the answer to the newest page");
    assert_eq!(fin.attr("type"), Some("result"), "{fin:?}");
    let text = String::from(&fin);
    let first = text
        .split("<first")
        .nth(1)
        .and_then(|rest| rest.split('>').nth(1))
        .and_then(|rest| rest.split('<').next())
        .expect("the page names its first item")
        .to_owned();
    guest.send(page("older", &first)).await;
    let older = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some("older")
        })
        .await
        .expect("the answer to the older page");
    assert_eq!(older.attr("type"), Some("result"), "{older:?}");
}

/// XEP-0313 in a non-anonymous room: a guest's archived message names its
/// real JID (`muc#user` item), so a client reading history knows who wrote
/// it even though the guest is seated under its bare JID. Both the host's
/// own account and the guest read it so.
#[tokio::test]
async fn a_guests_archived_message_names_its_real_jid() {
    let server = Server::hosting().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    guest.groupchat(ROOM, "archived", "for the record").await;
    alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some("for the record")
        })
        .await
        .expect("the guest's message at the owner");

    for (reader, id) in [(&mut alice, "mam-owner"), (&mut guest, "mam-guest")] {
        reader
            .send(
                Element::builder("iq", "jabber:client")
                    .attr(attr!("type"), "set")
                    .attr(attr!("id"), id)
                    .attr(attr!("to"), ROOM)
                    .append(
                        Element::builder("query", "urn:xmpp:mam:2")
                            .attr(attr!("queryid"), id)
                            .build(),
                    )
                    .build(),
            )
            .await;
        let result = reader
            .receives(ARRIVES, |stanza| {
                stanza.name() == "message"
                    && stanza.attr("from") == Some(ROOM)
                    && String::from(stanza).contains("for the record")
            })
            .await
            .unwrap_or_else(|| panic!("the guest's archived message for {id}"));
        let real_jid = result
            .get_child("result", "urn:xmpp:mam:2")
            .and_then(|result| result.get_child("forwarded", "urn:xmpp:forward:0"))
            .and_then(|forwarded| forwarded.get_child("message", "jabber:client"))
            .and_then(|message| message.get_child("x", NS_MUC_USER))
            .and_then(|x| x.get_child("item", NS_MUC_USER))
            .and_then(|item| item.attr("jid"))
            .map(|jid| jid.split('/').next().unwrap_or(jid).to_owned());
        assert_eq!(real_jid.as_deref(), Some(GUEST_ACCOUNT), "{id}: {result:?}");
    }
}

const SPACES: &str = "spaces.example.com";
const SPACE: &str = "dev";
const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_PUBSUB_EVENT: &str = "http://jabber.org/protocol/pubsub#event";
const NS_BOOKMARKS2: &str = "urn:xmpp:bookmarks:1";

/// `<pubsub/>` of `child`.
fn pubsub(child: Element) -> Element {
    Element::builder("pubsub", NS_PUBSUB).append(child).build()
}

/// `<subscribe/>` or `<unsubscribe/>` of the Space for `jid`.
fn subscription(name: &str, jid: &str) -> Element {
    pubsub(
        Element::builder(name, NS_PUBSUB)
            .attr(attr!("node"), SPACE)
            .attr(attr!("jid"), jid)
            .build(),
    )
}

/// `<publish/>` of the XEP-0402 bookmark of [`ROOM`] to the Space.
fn publish_bookmark() -> Element {
    pubsub(
        Element::builder("publish", NS_PUBSUB)
            .attr(attr!("node"), SPACE)
            .append(
                Element::builder("item", NS_PUBSUB)
                    .attr(attr!("id"), ROOM)
                    .append(
                        Element::builder("conference", NS_BOOKMARKS2)
                            .attr(attr!("name"), "lounge")
                            .build(),
                    )
                    .build(),
            )
            .build(),
    )
}

/// `<retract/>` of the bookmark of [`ROOM`] from the Space.
fn retract_bookmark() -> Element {
    pubsub(
        Element::builder("retract", NS_PUBSUB)
            .attr(attr!("node"), SPACE)
            .append(
                Element::builder("item", NS_PUBSUB)
                    .attr(attr!("id"), ROOM)
                    .build(),
            )
            .build(),
    )
}

/// Whether `stanza` is an event notification of the Space from the Spaces
/// service to `to`, carrying `child` (`item` or `retract`) of the room.
fn space_event(stanza: &Element, to: &str, child: &str) -> bool {
    stanza.name() == "message"
        && stanza.attr("from") == Some(SPACES)
        && stanza.attr("to") == Some(to)
        && stanza
            .children()
            .filter(|event| event.is("event", NS_PUBSUB_EVENT))
            .flat_map(Element::children)
            .filter(|items| items.name() == "items" && items.attr("node") == Some(SPACE))
            .flat_map(Element::children)
            .any(|named| named.name() == child && named.attr("id") == Some(ROOM))
}

/// A public Space of the default tenant, whose owner `alice` lists
/// [`ROOM`] in it (a public room, or a hidden one) once asked to.
async fn public_space(server: &Server, room_public: bool) -> Client {
    use waddle_xmpp::pubsub::NodeConfig;

    let alice = server.room_owner(room_public).await;
    let spaces: jid::BareJid = SPACES.parse().expect("spaces jid");
    let storage = &server.state.deps.protocol.pubsub_storage;
    storage
        .get_or_create_node(&spaces, SPACE)
        .await
        .expect("the Space node");
    storage
        .update_node_config(&spaces, SPACE, &NodeConfig::spaces_public())
        .await
        .expect("the Space's configuration");
    alice
}

async fn subscribed(guest: &mut Client, id: &str) {
    let answer = guest
        .set(SPACES, id, subscription("subscribe", GUEST_ACCOUNT))
        .await;
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
}

#[tokio::test]
async fn a_subscribed_guest_is_notified_of_what_a_space_lists_and_withdraws() {
    let server = Server::hosting().await;
    let mut alice = public_space(&server, true).await;
    let mut guest = server.guest().await;
    let mut bystander = server
        .client("waddle.rawkode.chat", "rawkode.chat", "bystander", "web")
        .await;
    subscribed(&mut guest, "subscribe").await;

    let published = alice.set(SPACES, "publish", publish_bookmark()).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    let event = guest
        .receives(ARRIVES, |stanza| space_event(stanza, GUEST, "item"))
        .await
        .expect("the guest is notified of the listed room");
    assert_eq!(event.attr("type"), Some("headline"), "{event:?}");
    // The publisher is not told to a subscriber at another server.
    assert!(!String::from(&event).contains("publisher="), "{event:?}");

    let retracted = alice.set(SPACES, "retract", retract_bookmark()).await;
    assert_eq!(retracted.attr("type"), Some("result"), "{retracted:?}");
    guest
        .receives(ARRIVES, |stanza| space_event(stanza, GUEST, "retract"))
        .await
        .expect("the guest is notified of the retraction");

    // An account of the guest's tenant that never subscribed hears nothing.
    assert!(
        bystander
            .receives(QUIET, |stanza| stanza.name() == "message"
                && stanza.attr("from") == Some(SPACES))
            .await
            .is_none(),
        "a non-subscriber was notified"
    );
}

#[tokio::test]
async fn a_guest_is_not_told_of_a_hidden_room_a_space_lists() {
    let server = Server::hosting().await;
    let mut alice = public_space(&server, false).await;
    let mut guest = server.guest().await;
    subscribed(&mut guest, "subscribe").await;

    let published = alice.set(SPACES, "publish", publish_bookmark()).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    assert!(
        guest
            .receives(QUIET, |stanza| stanza.name() == "message"
                && stanza.attr("from") == Some(SPACES))
            .await
            .is_none(),
        "a hidden room was told to a guest"
    );
}

#[tokio::test]
async fn a_guest_that_unsubscribed_is_notified_of_nothing() {
    let server = Server::hosting().await;
    let mut alice = public_space(&server, true).await;
    let mut guest = server.guest().await;
    subscribed(&mut guest, "subscribe").await;
    let answer = guest
        .set(SPACES, "leave", subscription("unsubscribe", GUEST_ACCOUNT))
        .await;
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");

    let published = alice.set(SPACES, "publish", publish_bookmark()).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    assert!(
        guest
            .receives(QUIET, |stanza| stanza.name() == "message"
                && stanza.attr("from") == Some(SPACES))
            .await
            .is_none(),
        "an unsubscribed guest was notified"
    );
}

#[tokio::test]
async fn a_guest_that_closed_every_resource_is_forgotten_by_the_space() {
    let server = Server::hosting().await;
    let mut alice = public_space(&server, true).await;
    let mut guest = server.guest().await;
    subscribed(&mut guest, "subscribe").await;
    drop(guest);
    tokio::time::sleep(QUIET).await;

    // A later session of the account is notified only once it subscribes
    // again: the subscription does not outlive a guest that left.
    let published = alice.set(SPACES, "publish", publish_bookmark()).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    let mut again = server.guest().await;
    assert!(
        again
            .receives(QUIET, |stanza| stanza.name() == "message"
                && stanza.attr("from") == Some(SPACES))
            .await
            .is_none(),
        "a returning guest was notified without subscribing"
    );
}

#[test]
fn a_co_hosted_home_is_admitted_without_privilege_and_never_on_a_stream() {
    use waddle_server::permissions::host_grant::{
        PrincipalEvidence, PrincipalPolicy, RemoteRefusal, RoomAffiliation, ServedAccountDomains,
        StreamEvidence,
    };
    use waddle_server::s2s::conn::AuthenticationStrength;
    use waddle_server::s2s::verify::TrustProfileKind;
    use waddle_xmpp::identity::CanonicalDomain;

    let domain = |raw: &str| CanonicalDomain::parse_canonical(raw).expect("a canonical domain");
    let policy = PrincipalPolicy::new(ServedAccountDomains::new([domain("example.com")]), None)
        .with_co_hosted([domain("rawkode.chat")]);
    let guest: jid::BareJid = GUEST_ACCOUNT.parse().expect("bare JID");

    // The guest's own request, as its home hands it to the room.
    let witness = policy.witness(
        &guest,
        &PrincipalEvidence::Stream(StreamEvidence::co_hosted()),
    );
    assert!(witness.grants_honoured(), "{witness:?}");
    assert!(!witness.privilege_honoured(), "{witness:?}");
    assert_eq!(
        witness.honour(RoomAffiliation::Member),
        RoomAffiliation::Member
    );
    assert_eq!(
        witness.honour(RoomAffiliation::Outcast),
        RoomAffiliation::Outcast
    );
    assert_eq!(
        witness.honour(RoomAffiliation::Owner),
        RoomAffiliation::None
    );
    assert_eq!(
        witness.honour(RoomAffiliation::Admin),
        RoomAffiliation::None
    );
    // A seated guest the room names without a request.
    assert!(policy
        .witness(&guest, &PrincipalEvidence::NoStream)
        .grants_honoured());
    // A real S2S stream claiming an account of a co-hosted tenant.
    let stream = StreamEvidence::for_test(
        AuthenticationStrength::Pkix,
        Some(TrustProfileKind::PublicWebPki),
    );
    let claimed = policy.witness(&guest, &PrincipalEvidence::Stream(stream));
    assert_eq!(
        claimed.remote().map(|remote| remote.admission()),
        Some(Err(RemoteRefusal::CoHostedDomainOnStream))
    );
    // Configuring the same account as an administrator cannot authenticate
    // a peer stream claiming its identity.
    let admin_policy = policy.clone().with_admins([guest.clone()]);
    let claimed = admin_policy.witness(&guest, &PrincipalEvidence::Stream(stream));
    assert_eq!(
        claimed.remote().map(|remote| remote.admission()),
        Some(Err(RemoteRefusal::CoHostedDomainOnStream))
    );
    // A home the policy is not told of is not admitted while S2S is off.
    let stranger: jid::BareJid = "eve@stranger.test".parse().expect("bare JID");
    assert!(!policy
        .witness(
            &stranger,
            &PrincipalEvidence::Stream(StreamEvidence::co_hosted())
        )
        .grants_honoured());
}

#[test]
fn a_manifest_that_still_lists_federation_peers_loads_and_ignores_them() {
    let spec: TenantManifestSpec = serde_json::from_str(
        r#"{
            "tenantId": "example.com",
            "hostnames": ["example.com"],
            "admins": ["admin@example.com"],
            "federation": { "peers": ["rawkode.chat", "Not A Tenant"], "trustedHomes": ["stranger.test"] }
        }"#,
    )
    .expect("a manifest with the removed peers key still parses");
    assert_eq!(spec.federation.trusted_homes, vec!["stranger.test"]);
}

#[test]
fn every_other_tenant_is_co_hosted() {
    use waddle_server::server::tenant_routing::{ResolvedTenant, TenantHostResolver};

    let fallback = ResolvedTenant::from_static_defaults(
        waddle_broker_core::identity::TenantId::parse("example.com").expect("tenant id"),
        "http://example.com",
        &url::Url::parse("ws://example.com/ws").expect("ws url"),
        "example.com".parse().expect("domain"),
        "muc.example.com".parse().expect("muc domain"),
        "spaces.example.com".parse().expect("spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::none(
            &"example.com".parse().expect("domain"),
        ),
    )
    .expect("fallback tenant");
    let id = |raw: &str| waddle_broker_core::identity::TenantId::parse(raw).expect("tenant id");
    let resolver = TenantHostResolver::multi_tenant(
        fallback.clone(),
        &[
            tenant("example.com", "example.com"),
            tenant("rawkode.chat", "waddle.rawkode.chat"),
            tenant("stranger.test", "stranger.test"),
        ],
    )
    .expect("resolver");
    // Tenants are co-hosted without any manifest naming the others.
    assert!(resolver.co_hosted(&id("rawkode.chat"), &id("example.com")));
    assert!(resolver.co_hosted(&id("example.com"), &id("rawkode.chat")));
    assert!(resolver.co_hosted(&id("example.com"), &id("stranger.test")));
    assert!(!resolver.co_hosted(&id("example.com"), &id("example.com")));
    assert!(!resolver.co_hosted(&id("example.com"), &id("nobody.test")));
    let mut others: Vec<String> = resolver
        .co_hosted_tenants_of(&id("example.com"))
        .iter()
        .map(|peer| peer.tenant_id.as_str().to_owned())
        .collect();
    others.sort();
    assert_eq!(
        others,
        vec!["rawkode.chat".to_owned(), "stranger.test".to_owned()]
    );
    assert_eq!(
        resolver
            .tenant_for_muc_domain("muc.rawkode.chat")
            .map(|tenant| tenant.tenant_id.as_str().to_owned()),
        Some("rawkode.chat".to_owned())
    );
    // Each lookup answers from its own domain kind: another tenant's
    // account domain is no MUC service, a MUC service is no account domain,
    // and a domain no active tenant runs names nobody.
    assert!(resolver.tenant_for_muc_domain("rawkode.chat").is_none());
    let active: Vec<String> = resolver
        .active_tenants()
        .iter()
        .map(|tenant| tenant.tenant_id.as_str().to_owned())
        .collect();
    assert!(active.contains(&"rawkode.chat".to_owned()));
    assert!(active.contains(&"example.com".to_owned()));
    assert!(resolver
        .tenant_for_account_domain("muc.rawkode.chat")
        .is_none());
    assert!(resolver.tenant_for_account_domain("nobody.test").is_none());
    assert_eq!(
        resolver
            .tenant_for_account_domain("rawkode.chat")
            .map(|tenant| tenant.tenant_id.as_str().to_owned()),
        Some("rawkode.chat".to_owned())
    );
    // A single-tenant server hosts no other tenant.
    let single = TenantHostResolver::single_tenant(fallback);
    assert!(single.co_hosted_tenants_of(&id("example.com")).is_empty());
    assert!(!single.co_hosted(&id("example.com"), &id("rawkode.chat")));
}

// Every tenant hosts guests of every other tenant. The cases below run the
// room and Spaces hosts of a non-default tenant, and between two non-default
// tenants, in both directions.

/// One tenant of [`Server::hosting`]: where its accounts connect and the
/// services it serves.
#[derive(Clone, Copy)]
struct Tenant {
    host: &'static str,
    domain: &'static str,
    muc: &'static str,
    spaces: &'static str,
}

const DEFAULT: Tenant = Tenant {
    host: "example.com",
    domain: "example.com",
    muc: "muc.example.com",
    spaces: "spaces.example.com",
};
const RAWKODE: Tenant = Tenant {
    host: "waddle.rawkode.chat",
    domain: "rawkode.chat",
    muc: "muc.rawkode.chat",
    spaces: "spaces.rawkode.chat",
};
const STRANGER: Tenant = Tenant {
    host: "stranger.test",
    domain: "stranger.test",
    muc: "muc.stranger.test",
    spaces: "spaces.stranger.test",
};

impl Tenant {
    fn room(&self) -> String {
        ["lounge@", self.muc].concat()
    }

    /// `guest`, seated in a room of this tenant under its bare JID.
    fn occupant_of(&self, guest: &Tenant, localpart: &str) -> String {
        [self.room().as_str(), "/", localpart, "@", guest.domain].concat()
    }
}

impl Server {
    /// `alice` of `tenant`, an owner of the tenant's server, who creates its
    /// `lounge` room, public or hidden.
    async fn owner_of(&self, tenant: &Tenant, public: bool) -> Client {
        make_deployment_owner_of(&self.state, tenant).await;
        let mut alice = self
            .client(tenant.host, tenant.domain, "alice", "desk")
            .await;
        let room = tenant.room();
        let own = alice.join(&room, "alice").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let answer = alice.set(&room, "config", public_form(public)).await;
        assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
        alice
    }

    async fn account_of(&self, tenant: &Tenant, localpart: &str) -> Client {
        self.client(tenant.host, tenant.domain, localpart, "web")
            .await
    }
}

async fn make_deployment_owner_of(state: &WebSocketState, tenant: &Tenant) {
    waddle_server::test_support::make_server_owner(state, &["alice@", tenant.domain].concat())
        .await;
}

/// Every ordered pair of distinct tenants of [`Server::hosting`]: the host
/// and the guest's tenant, the default tenant on either side or on neither.
fn directions() -> Vec<(Tenant, Tenant)> {
    let all = [DEFAULT, RAWKODE, STRANGER];
    all.iter()
        .flat_map(|host| {
            all.iter()
                .filter(move |guest| guest.domain != host.domain)
                .map(move |guest| (*host, *guest))
        })
        .collect()
}

/// A guest of `guest_home` joins the public `lounge` of `host`, and chat
/// flows both ways. `Err` names the step that did not hold.
async fn guest_chats_in_room_of(host: Tenant, guest_home: Tenant) -> Result<(), String> {
    let server = Server::hosting().await;
    let mut alice = server.owner_of(&host, true).await;
    let mut guest = server.account_of(&guest_home, "gus").await;
    let room = host.room();
    let own = guest.join(&room, "gus").await;
    if own.attr("type").is_some() {
        return Err(format!("the join was refused: {own:?}"));
    }
    let occupant = host.occupant_of(&guest_home, "gus");
    if own.attr("from") != Some(occupant.as_str()) {
        return Err(format!("the guest is not seated as {occupant}: {own:?}"));
    }
    let (role, affiliation, _) = item(&own).ok_or("the guest has no item")?;
    if (role.as_str(), affiliation.as_str()) != ("participant", "none") {
        return Err(format!("the guest holds {role}/{affiliation}"));
    }
    // The room's owner sees the guest under its real bare JID.
    let seen = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence" && stanza.attr("from") == Some(occupant.as_str())
        })
        .await
        .ok_or("the guest's presence did not reach the owner")?;
    let (_, _, real) = item(&seen).ok_or("the owner's item")?;
    let guest_account = ["gus@", guest_home.domain].concat();
    if real
        .as_deref()
        .map(|real| real.split('/').next().unwrap_or(real))
        != Some(guest_account.as_str())
    {
        return Err(format!("the owner sees {real:?}"));
    }

    guest.groupchat(&room, "g1", "hello there").await;
    let at_owner = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(occupant.as_str())
        })
        .await
        .ok_or("the guest's message did not reach the owner")?;
    if body(&at_owner).as_deref() != Some("hello there") {
        return Err(format!("the owner got {at_owner:?}"));
    }
    // The room reflects the guest's own message to it (XEP-0045 §7.4).
    guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(occupant.as_str())
        })
        .await
        .ok_or("the guest's message was not reflected")?;
    alice.groupchat(&room, "o1", "welcome").await;
    let owner_occupant = [room.as_str(), "/alice"].concat();
    let at_guest = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(owner_occupant.as_str())
        })
        .await
        .ok_or("the owner's message did not reach the guest")?;
    if body(&at_guest).as_deref() != Some("welcome") {
        return Err(format!("the guest got {at_guest:?}"));
    }
    Ok(())
}

#[tokio::test]
async fn a_guest_of_any_tenant_joins_a_public_room_of_any_other_tenant() {
    let mut failures = Vec::new();
    for (host, guest_home) in directions() {
        if let Err(why) = guest_chats_in_room_of(host, guest_home).await {
            failures.push(format!("{} -> {}: {why}", guest_home.domain, host.domain));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A guest of `guest_home` posts to the public `lounge` of `host`, then reads
/// the room's archive (XEP-0313) as a client does on reload: its message is
/// there, read from the room's own tenant's archive. `Err` names the step
/// that did not hold.
async fn guest_reads_its_message_back_from_room_of(
    host: Tenant,
    guest_home: Tenant,
) -> Result<(), String> {
    let server = Server::hosting().await;
    let _alice = server.owner_of(&host, true).await;
    let mut guest = server.account_of(&guest_home, "gus").await;
    let room = host.room();
    let own = guest.join(&room, "gus").await;
    if own.attr("type").is_some() {
        return Err(format!("the join was refused: {own:?}"));
    }
    let occupant = host.occupant_of(&guest_home, "gus");
    guest
        .groupchat(&room, "g1", "still here after reload")
        .await;
    guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(occupant.as_str())
        })
        .await
        .ok_or("the guest's message was not reflected")?;
    guest
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "mam")
                .attr(attr!("to"), room.as_str())
                .append(
                    Element::builder("query", "urn:xmpp:mam:2")
                        .attr(attr!("queryid"), "history")
                        .build(),
                )
                .build(),
        )
        .await;
    let mut archived = Vec::new();
    loop {
        let stanza = guest
            .receives(ARRIVES, |stanza| {
                stanza.name() == "message"
                    && stanza.attr("from") == Some(room.as_str())
                    && stanza
                        .children()
                        .any(|child| child.is("result", "urn:xmpp:mam:2"))
                    || stanza.name() == "iq" && stanza.attr("id") == Some("mam")
            })
            .await
            .ok_or("the archive query was not answered")?;
        if stanza.name() == "iq" {
            if stanza.attr("type") != Some("result") {
                return Err(format!("the archive query was refused: {stanza:?}"));
            }
            break;
        }
        archived.push(String::from(&stanza));
    }
    if !archived
        .iter()
        .any(|result| result.contains("still here after reload"))
    {
        return Err(format!(
            "the guest's message is not in the archive: {archived:#?}"
        ));
    }
    Ok(())
}

#[tokio::test]
async fn a_guest_of_any_tenant_reads_its_message_from_the_archive_of_any_other_tenants_room() {
    let mut failures = Vec::new();
    for (host, guest_home) in directions() {
        if let Err(why) = guest_reads_its_message_back_from_room_of(host, guest_home).await {
            failures.push(format!("{} -> {}: {why}", guest_home.domain, host.domain));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn a_hidden_room_of_a_non_default_tenant_is_joined_by_its_address() {
    for guest_home in [DEFAULT, STRANGER] {
        let server = Server::hosting().await;
        let _alice = server.owner_of(&RAWKODE, false).await;
        let mut guest = server.account_of(&guest_home, "gus").await;
        let own = guest.join(&RAWKODE.room(), "gus").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let absent = guest.join("nowhere@muc.rawkode.chat", "gus").await;
        assert_eq!(error_condition(&absent).as_deref(), Some("item-not-found"));
    }
}

#[tokio::test]
async fn a_non_default_tenants_room_applies_its_own_bans_and_membership() {
    let server = Server::hosting().await;
    let mut alice = server.owner_of(&RAWKODE, true).await;
    let room = RAWKODE.room();
    // A ban of one tenant's account is not a ban of the same account's
    // standing anywhere else: the default tenant's guest is let in, the
    // banned stranger is not.
    let banned = alice
        .set(&room, "ban", affiliation("eve@stranger.test", "outcast"))
        .await;
    assert_eq!(banned.attr("type"), Some("result"), "{banned:?}");
    let mut eve = server.account_of(&STRANGER, "eve").await;
    let refused = eve.join(&room, "eve").await;
    assert_eq!(error_condition(&refused).as_deref(), Some("forbidden"));
    let mut bob = server.account_of(&DEFAULT, "bob").await;
    let own = bob.join(&room, "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    // A members-only room admits only the member guests, as the room's own
    // tenant records them.
    let closed = alice
        .set(
            &room,
            "members-only",
            owner_form(&[("muc#roomconfig_membersonly", "1")]),
        )
        .await;
    assert_eq!(closed.attr("type"), Some("result"), "{closed:?}");
    let mut carol = server.account_of(&DEFAULT, "carol").await;
    let refused = carol.join(&room, "carol").await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("registration-required")
    );
    let granted = alice
        .set(&room, "member", affiliation("carol@example.com", "member"))
        .await;
    assert_eq!(granted.attr("type"), Some("result"), "{granted:?}");
    let own = carol.join(&room, "carol").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    assert_eq!(item(&own).expect("item").1, "member");

    // Moderation is never granted to a guest of another tenant.
    let refused = alice
        .set(&room, "admin", affiliation("carol@example.com", "admin"))
        .await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
}

#[tokio::test]
async fn a_rooms_admission_is_decided_by_the_tenant_that_hosts_it() {
    // Both tenants have a `lounge`. Only the default tenant's is made
    // members-only: the guest enters the other and not that one, and the
    // non-default tenant's settings change nothing of the default's.
    let server = Server::hosting().await;
    let _rawkode_owner = server.owner_of(&RAWKODE, true).await;
    let mut default_owner = server.owner_of(&DEFAULT, true).await;
    let members_only = default_owner
        .set(
            &DEFAULT.room(),
            "members-only",
            owner_form(&[("muc#roomconfig_membersonly", "1")]),
        )
        .await;
    assert_eq!(
        members_only.attr("type"),
        Some("result"),
        "{members_only:?}"
    );
    let mut guest = server.account_of(&STRANGER, "gus").await;
    let own = guest.join(&RAWKODE.room(), "gus").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    let refused = guest.join(&DEFAULT.room(), "gus").await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("registration-required"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_guest_is_refused_a_request_to_an_account_of_a_non_default_host_tenant() {
    let server = Server::hosting().await;
    let _alice = server.owner_of(&RAWKODE, true).await;
    let mut guest = server.account_of(&DEFAULT, "gus").await;
    for to in ["alice@rawkode.chat", "alice@rawkode.chat/desk"] {
        let answer = guest.get(to, "account", disco_info()).await;
        assert_eq!(answer.attr("type"), Some("error"), "{answer:?}");
        assert_eq!(
            error_condition(&answer).as_deref(),
            Some("service-unavailable"),
            "{answer:?}"
        );
    }
    // The other services stay refused as to a remote principal.
    for to in ["upload.rawkode.chat", "push.rawkode.chat"] {
        let answer = guest.get(to, "service", disco_info()).await;
        assert_eq!(answer.attr("type"), Some("error"), "{answer:?}");
    }
}

#[tokio::test]
async fn a_non_default_tenants_server_domain_and_services_answer_every_other_tenant() {
    for guest_home in [DEFAULT, STRANGER] {
        let server = Server::hosting().await;
        let mut guest = server.account_of(&guest_home, "gus").await;
        let items = guest.get("rawkode.chat", "items", disco_items()).await;
        assert_eq!(items.attr("type"), Some("result"), "{items:?}");
        let listed = item_jids(&items);
        assert!(
            listed.contains(&"muc.rawkode.chat".to_owned()),
            "{listed:?}"
        );
        assert!(
            listed.contains(&"spaces.rawkode.chat".to_owned()),
            "{listed:?}"
        );
        let rooms = guest.get("muc.rawkode.chat", "rooms", disco_items()).await;
        assert_eq!(rooms.attr("type"), Some("result"), "{rooms:?}");
    }
}

#[tokio::test]
async fn a_non_default_tenants_rooms_listed_to_a_guest_are_only_the_public_ones() {
    let server = Server::hosting().await;
    let mut alice = server.owner_of(&RAWKODE, true).await;
    let hidden = "private@muc.rawkode.chat";
    let own = alice.join(hidden, "alice").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    let answer = alice.set(hidden, "config", public_form(false)).await;
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
    let mut guest = server.account_of(&STRANGER, "gus").await;
    let rooms = guest.get("muc.rawkode.chat", "rooms", disco_items()).await;
    assert_eq!(rooms.attr("type"), Some("result"), "{rooms:?}");
    assert_eq!(item_jids(&rooms), vec![RAWKODE.room()], "{rooms:?}");
}

#[tokio::test]
async fn a_non_default_tenants_spaces_service_lists_its_public_spaces_to_every_other_tenant() {
    use waddle_xmpp::pubsub::NodeConfig;

    for guest_home in [DEFAULT, STRANGER] {
        let server = Server::hosting().await;
        let spaces: jid::BareJid = RAWKODE.spaces.parse().expect("spaces jid");
        let storage = &server.state.deps.protocol.pubsub_storage;
        for (node, config) in [
            ("open", NodeConfig::spaces_public()),
            ("closed", NodeConfig::spaces_private()),
        ] {
            storage
                .get_or_create_node(&spaces, node)
                .await
                .expect("the Space node");
            storage
                .update_node_config(&spaces, node, &config)
                .await
                .expect("the Space's configuration");
        }

        let mut guest = server.account_of(&guest_home, "gus").await;
        let info = guest.get(RAWKODE.spaces, "spaces-info", disco_info()).await;
        assert_eq!(info.attr("type"), Some("result"), "{info:?}");
        assert_eq!(info.attr("from"), Some(RAWKODE.spaces));
        let items = guest
            .get(RAWKODE.spaces, "spaces-items", disco_items())
            .await;
        assert_eq!(items.attr("type"), Some("result"), "{items:?}");
        let nodes: Vec<String> = items
            .children()
            .flat_map(Element::children)
            .filter(|child| child.name() == "item")
            .filter_map(|item| item.attr("node").map(str::to_owned))
            .collect();
        assert_eq!(nodes, vec!["open".to_owned()], "{items:?}");
        let closed = guest
            .get(
                RAWKODE.spaces,
                "closed-info",
                Element::builder("query", NS_DISCO_INFO)
                    .attr(attr!("node"), "closed")
                    .build(),
            )
            .await;
        assert_eq!(
            error_condition(&closed).as_deref(),
            Some("item-not-found"),
            "{closed:?}"
        );
        // The default tenant's Spaces service holds no Space: the
        // non-default tenant's are its own.
        let other = guest
            .get(DEFAULT.spaces, "default-items", disco_items())
            .await;
        assert_eq!(other.attr("type"), Some("result"), "{other:?}");
        assert!(
            other
                .children()
                .flat_map(Element::children)
                .all(|child| child.name() != "item"),
            "{other:?}"
        );
    }
}

const NS_VCARD: &str = "vcard-temp";

fn vcard_request() -> Element {
    Element::builder("vCard", NS_VCARD).build()
}

fn photo_card() -> Element {
    let text = |name: &str, value: &str| Element::builder(name, NS_VCARD).append(value).build();
    Element::builder("vCard", NS_VCARD)
        .append(text("FN", "Stefan Ruzitschka"))
        .append(
            Element::builder("PHOTO", NS_VCARD)
                .append(text("TYPE", "image/png"))
                .append(text("BINVAL", "iVBORw0KGgo="))
                .build(),
        )
        .build()
}

async fn store_card(server: &Server, account: &str) {
    let account: jid::BareJid = account.parse().expect("an account JID");
    let db = server.state.deps.app_state.db_pool.global().clone();
    waddle_server::vcard::VCardStore::new(Arc::new(db))
        .set(&account, &photo_card())
        .await
        .expect("a stored vCard");
}

#[tokio::test]
async fn an_account_reads_the_profile_photo_of_an_account_of_another_tenant() {
    for (host, reader_home) in directions() {
        let server = Server::hosting().await;
        let mut stefan = server.account_of(&host, "stefan").await;
        let stefan_jid = ["stefan@", host.domain].concat();
        store_card(&server, &stefan_jid).await;
        let mut gus = server.account_of(&reader_home, "gus").await;

        let answer = gus.get(&stefan_jid, "card", vcard_request()).await;
        let from = (host.domain, reader_home.domain);
        assert_eq!(answer.attr("type"), Some("result"), "{from:?}: {answer:?}");
        assert_eq!(answer.attr("from"), Some(stefan_jid.as_str()), "{from:?}");
        let binval = answer
            .get_child("vCard", NS_VCARD)
            .and_then(|card| card.get_child("PHOTO", NS_VCARD))
            .and_then(|photo| photo.get_child("BINVAL", NS_VCARD))
            .map(Element::text);
        assert_eq!(
            binval.as_deref(),
            Some("iVBORw0KGgo="),
            "{from:?}: {answer:?}"
        );

        // The account the card belongs to does not see the read.
        assert!(
            stefan.receives(QUIET, |_| true).await.is_none(),
            "{from:?}: the read is answered on the account's behalf"
        );

        // A nonexistent account is `service-unavailable`, as over S2S.
        let missing = gus
            .get(
                &["nobody@", host.domain].concat(),
                "missing",
                vcard_request(),
            )
            .await;
        assert_eq!(
            error_condition(&missing).as_deref(),
            Some("service-unavailable"),
            "{from:?}: {missing:?}"
        );
    }
}

#[tokio::test]
async fn an_account_that_blocks_a_reader_of_another_tenant_shows_it_no_photo() {
    assert_blocked_profile(&Server::hosting().await).await;
}

async fn with_co_hosted_admin() -> Server {
    let mut host = tenant(RAWKODE.domain, RAWKODE.host);
    host.admins.push("gus@example.com".to_owned());
    Server::start(&[tenant(DEFAULT.domain, DEFAULT.host), host]).await
}

#[tokio::test]
async fn a_co_hosted_admin_cannot_bypass_a_profile_block() {
    assert_blocked_profile(&with_co_hosted_admin().await).await;
}

async fn assert_blocked_profile(server: &Server) {
    let mut stefan = server.account_of(&RAWKODE, "stefan").await;
    store_card(server, "stefan@rawkode.chat").await;
    let mut gus = server.account_of(&DEFAULT, "gus").await;
    stefan
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "block")
                .append(
                    Element::builder("block", "urn:xmpp:blocking")
                        .append(
                            Element::builder("item", "urn:xmpp:blocking")
                                .attr(attr!("jid"), "gus@example.com")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .await;
    let blocked = stefan
        .receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some("block")
        })
        .await
        .expect("the answer to the block");
    assert_eq!(blocked.attr("type"), Some("result"), "{blocked:?}");

    let answer = gus
        .get("stefan@rawkode.chat", "card", vcard_request())
        .await;
    assert_eq!(
        error_condition(&answer).as_deref(),
        Some("service-unavailable"),
        "{answer:?}"
    );
}

#[tokio::test]
async fn an_account_reads_the_avatar_nodes_of_an_account_of_another_tenant() {
    for (host, reader_home) in directions() {
        let server = Server::hosting().await;
        assert_avatar_nodes(&server, &host, &reader_home).await;
    }
}

#[tokio::test]
async fn a_co_hosted_admin_reads_the_avatar_nodes_of_an_account_of_the_administered_tenant() {
    assert_avatar_nodes(&with_co_hosted_admin().await, &RAWKODE, &DEFAULT).await;
}

async fn assert_avatar_nodes(server: &Server, host: &Tenant, reader_home: &Tenant) {
    let _stefan = server.account_of(host, "stefan").await;
    let stefan_jid = ["stefan@", host.domain].concat();
    let account: jid::BareJid = stefan_jid.parse().expect("an account JID");
    let mut gus = server.account_of(reader_home, "gus").await;
    let storage = &server.state.deps.protocol.pubsub_storage;
    for (node, payload) in [
        (
            "urn:xmpp:avatar:data",
            Element::builder("data", "urn:xmpp:avatar:data")
                .append("iVBORw0KGgo=")
                .build(),
        ),
        (
            "urn:xmpp:avatar:metadata",
            Element::builder("metadata", "urn:xmpp:avatar:metadata")
                .append(
                    Element::builder("info", "urn:xmpp:avatar:metadata")
                        .attr(attr!("id"), "abc")
                        .attr(attr!("bytes"), "8")
                        .attr(attr!("type"), "image/png")
                        .attr(attr!("width"), "1")
                        .attr(attr!("height"), "1")
                        .build(),
                )
                .build(),
        ),
    ] {
        let item = waddle_xmpp::pubsub::PubSubItem::new(Some("abc".to_owned()), Some(payload));
        storage
            .publish_item(&account, node, &item, Some(&account), true)
            .await
            .expect("a published item");
        // The requests a client makes: the newest metadata item, and the
        // data item the metadata named.
        let mut items = Element::builder("items", "http://jabber.org/protocol/pubsub")
            .attr(attr!("node"), node);
        items = if node == "urn:xmpp:avatar:data" {
            items.append(
                Element::builder("item", "http://jabber.org/protocol/pubsub")
                    .attr(attr!("id"), "abc")
                    .build(),
            )
        } else {
            items.attr(attr!("max_items"), "1")
        };
        let pubsub = Element::builder("pubsub", "http://jabber.org/protocol/pubsub")
            .append(items.build())
            .build();
        let answer = gus.get(&stefan_jid, "avatar", pubsub).await;
        let from = (host.domain, reader_home.domain, node);
        assert_eq!(answer.attr("type"), Some("result"), "{from:?}: {answer:?}");
        let ns = "http://jabber.org/protocol/pubsub";
        let delivered = answer
            .get_child("pubsub", ns)
            .and_then(|pubsub| pubsub.get_child("items", ns))
            .and_then(|items| items.get_child("item", ns))
            .unwrap_or_else(|| panic!("{from:?}: no item in {answer:?}"));
        assert_eq!(delivered.attr("id"), Some("abc"), "{from:?}: {answer:?}");
        let payload = delivered
            .children()
            .next()
            .unwrap_or_else(|| panic!("{from:?}: an empty item in {answer:?}"));
        if node == "urn:xmpp:avatar:data" {
            assert_eq!(payload.text(), "iVBORw0KGgo=", "{from:?}: {answer:?}");
        } else {
            let info = payload
                .get_child("info", "urn:xmpp:avatar:metadata")
                .unwrap_or_else(|| panic!("{from:?}: no info in {answer:?}"));
            assert_eq!(info.attr("id"), Some("abc"), "{from:?}: {answer:?}");
            assert_eq!(info.attr("type"), Some("image/png"), "{from:?}: {answer:?}");
        }
    }
}
