//! XEP-0045 between tenants of one server process: an account of one tenant
//! joins a room of another tenant it federates with, as that room's remote
//! occupant (`server::routes::websocket::co_hosted_rooms`; ADR-0020 D8 and
//! D10 at the room's effect boundary, ADR-0021 tenant isolation).
//!
//! The server hosts three tenants: `example.com` (the default tenant, MUC
//! service `muc.example.com`), `rawkode.chat` (served at
//! `waddle.rawkode.chat`) and `stranger.test`. `example.com` and
//! `rawkode.chat` list each other as federation peers; `stranger.test`
//! lists nobody. Every client connects to the one WebSocket endpoint and is
//! routed to its tenant by the HTTP `Host` of its upgrade.
//!
//! `rawkode@rawkode.chat` enters a `federated` room of `example.com` under
//! its own address, is seen by the room's occupants, and sends and receives
//! the room's messages. The room's own rules decide it as for any remote
//! occupant: a room that is not federated is not found, a ban and a
//! members-only room keep it out, and it never gains moderation. A tenant
//! that does not federate is not routed, and a guest reaches nothing of the
//! host tenant but the federated room.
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
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    make_deployment_owner, router, seed_local_account, websocket_state_with_tenants, WebSocketState,
};
use waddle_ws_test_support::WsXmppClient;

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
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
const HOME_FEDERATION_FEATURE: &str = "urn:waddle:s2s:0";

/// How long a case waits for something that should arrive.
pub(crate) const ARRIVES: Duration = Duration::from_secs(10);
/// How long a case waits before concluding that nothing arrives.
const QUIET: Duration = Duration::from_secs(1);

fn tenant(tenant_id: &str, host: &str, peers: &[&str]) -> TenantManifestSpec {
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
        federation: TenantFederationSpec {
            peers: peers.iter().map(|peer| (*peer).to_owned()).collect(),
            ..Default::default()
        },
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
        let state = websocket_state_with_tenants(manifests).await;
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

    async fn federating() -> Self {
        Self::start(&[
            tenant("example.com", "example.com", &["rawkode.chat"]),
            tenant("rawkode.chat", "waddle.rawkode.chat", &["example.com"]),
            tenant("stranger.test", "stranger.test", &[]),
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
        let _ = NativeUserStore::new(self.state.deps.app_state.db_pool.global_actor().clone())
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
    /// [`ROOM`] and sets its `federated` setting to `federated`.
    async fn room_owner(&self, federated: bool) -> Client {
        make_deployment_owner(&self.state, "alice").await;
        let mut alice = self
            .client("example.com", "example.com", "alice", "desk")
            .await;
        let own = alice.join(ROOM, "alice").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let answer = alice.set(ROOM, "config", federated_form(federated)).await;
        assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
        alice
    }

    async fn guest(&self) -> Client {
        self.client("waddle.rawkode.chat", "rawkode.chat", "rawkode", "web")
            .await
    }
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

fn error_condition(stanza: &Element) -> Option<String> {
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

fn owner_form(fields: &[(&str, &str)]) -> Element {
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

fn federated_form(federated: bool) -> Element {
    owner_form(&[(
        "{urn:waddle:roomconfig}federated",
        if federated { "1" } else { "0" },
    )])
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

fn disco_info() -> Element {
    Element::builder("query", NS_DISCO_INFO).build()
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
async fn a_guest_joins_a_federated_room_under_its_own_address() {
    let server = Server::federating().await;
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
    let server = Server::federating().await;
    let _alice = server.room_owner(true).await;
    let mut guest = server.guest().await;
    let own = guest.join(ROOM, GUEST_ACCOUNT).await;
    assert_eq!(own.attr("from"), Some(GUEST_OCCUPANT), "{own:?}");
    assert!(statuses(&own).contains(&"110".to_owned()), "{own:?}");
    assert!(!statuses(&own).contains(&"210".to_owned()), "{own:?}");
}

#[tokio::test]
async fn a_guest_and_a_host_account_of_the_same_name_both_enter() {
    let server = Server::federating().await;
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

#[tokio::test]
async fn messages_flow_both_ways_between_a_guest_and_the_room() {
    let server = Server::federating().await;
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

#[tokio::test]
async fn a_room_that_is_not_federated_is_not_found() {
    let server = Server::federating().await;
    let _alice = server.room_owner(false).await;
    let mut guest = server.guest().await;
    let refused = guest.join(ROOM, "rawkode").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(error_condition(&refused).as_deref(), Some("item-not-found"));
    // A guest creates no room of another tenant.
    let mut guest_b = server.guest().await;
    let missing = guest_b.join("nowhere@muc.example.com", "rawkode").await;
    assert_eq!(
        error_condition(&missing).as_deref(),
        Some("item-not-found"),
        "{missing:?}"
    );
}

#[tokio::test]
async fn tenants_that_do_not_federate_are_not_routed() {
    let server = Server::federating().await;
    let _alice = server.room_owner(true).await;
    let mut eve = server
        .client("stranger.test", "stranger.test", "eve", "laptop")
        .await;
    let refused = eve.join(ROOM, "eve").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("remote-server-not-found")
    );

    // Federation needs both tenants to list each other.
    let one_sided = Server::start(&[
        tenant("example.com", "example.com", &[]),
        tenant("rawkode.chat", "waddle.rawkode.chat", &["example.com"]),
    ])
    .await;
    let _alice = one_sided.room_owner(true).await;
    let mut guest = one_sided.guest().await;
    let refused = guest.join(ROOM, "rawkode").await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("remote-server-not-found"),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_banned_guest_is_kept_out() {
    let server = Server::federating().await;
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
    let server = Server::federating().await;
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
    let server = Server::federating().await;
    let mut alice = server.room_owner(true).await;
    let closed = alice
        .set(
            ROOM,
            "members-only",
            owner_form(&[
                ("{urn:waddle:roomconfig}federated", "1"),
                ("muc#roomconfig_membersonly", "1"),
            ]),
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
    let server = Server::federating().await;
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
async fn a_guest_reaches_nothing_of_the_host_tenant_but_its_room() {
    let server = Server::federating().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;

    // The host tenant's accounts, server and services are another server's
    // to the guest's home: not routed while S2S is off.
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
    let bounced = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("id") == Some("dm")
        })
        .await
        .expect("the direct message's bounce");
    assert_eq!(
        error_condition(&bounced).as_deref(),
        Some("remote-server-not-found")
    );
    assert!(
        alice
            .receives(QUIET, |stanza| body(stanza).as_deref() == Some("psst"))
            .await
            .is_none(),
        "the direct message never reaches the host tenant's account"
    );
    for (id, to) in [
        ("server", "example.com"),
        ("spaces", "spaces.example.com"),
        ("upload", "upload.example.com"),
    ] {
        let answer = guest.get(to, id, disco_info()).await;
        assert_eq!(
            error_condition(&answer).as_deref(),
            Some("remote-server-not-found"),
            "{to}: {answer:?}"
        );
    }
    // The federated room itself answers.
    let room = guest.get(ROOM, "room-info", disco_info()).await;
    assert_eq!(room.attr("type"), Some("result"), "{room:?}");
    assert!(features(&room).contains(&NS_MUC.to_owned()), "{room:?}");
}

#[tokio::test]
async fn a_tenant_that_federates_advertises_it_to_its_accounts() {
    let server = Server::federating().await;
    let mut guest = server.guest().await;
    let home = guest.get("rawkode.chat", "home", disco_info()).await;
    assert!(
        features(&home).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{home:?}"
    );
    let mut eve = server
        .client("stranger.test", "stranger.test", "eve", "laptop")
        .await;
    let alone = eve.get("stranger.test", "home", disco_info()).await;
    assert!(
        !features(&alone).contains(&HOME_FEDERATION_FEATURE.to_owned()),
        "{alone:?}"
    );
}

#[tokio::test]
async fn a_guest_that_disconnects_leaves_the_room() {
    let server = Server::federating().await;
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
    let server = Server::federating().await;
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

#[tokio::test]
async fn a_guest_still_leaves_after_federation_is_withdrawn() {
    let server = Server::federating().await;
    let mut alice = server.room_owner(true).await;
    let (mut guest, _) = guest_in_room(&server, &mut alice).await;
    // The manifests reload without the peers while the guest is seated.
    let resolver = &server.state.deps.app_state.tenant_resolver;
    let withdrawn = resolver
        .build_table(&[
            tenant("example.com", "example.com", &[]),
            tenant("rawkode.chat", "waddle.rawkode.chat", &["example.com"]),
        ])
        .expect("routing table");
    resolver.replace_table(withdrawn);
    // A message is no longer routed to the room.
    guest.groupchat(ROOM, "after", "still there?").await;
    let bounced = guest
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.attr("id") == Some("after")
        })
        .await
        .expect("the message's bounce");
    assert_eq!(
        error_condition(&bounced).as_deref(),
        Some("remote-server-not-found")
    );
    // Its leave still removes it from the room.
    guest
        .send(
            Element::builder("presence", "jabber:client")
                .attr(attr!("to"), GUEST_OCCUPANT)
                .attr(attr!("type"), "unavailable")
                .build(),
        )
        .await;
    let left = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some(GUEST_OCCUPANT)
                && stanza.attr("type") == Some("unavailable")
        })
        .await;
    assert!(left.is_some(), "the owner is told that the guest left");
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
    // A tenant the policy does not federate with is not admitted while S2S
    // is off.
    let stranger: jid::BareJid = "eve@stranger.test".parse().expect("bare JID");
    assert!(!policy
        .witness(
            &stranger,
            &PrincipalEvidence::Stream(StreamEvidence::co_hosted())
        )
        .grants_honoured());
}

#[test]
fn federation_needs_both_tenants_and_canonical_distinct_peers() {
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
            tenant(
                "example.com",
                "example.com",
                &["rawkode.chat", "stranger.test"],
            ),
            tenant("rawkode.chat", "waddle.rawkode.chat", &["example.com"]),
            tenant("stranger.test", "stranger.test", &[]),
        ],
    )
    .expect("resolver");
    assert!(resolver.co_hosted_federation(&id("rawkode.chat"), &id("example.com")));
    assert!(resolver.co_hosted_federation(&id("example.com"), &id("rawkode.chat")));
    assert!(!resolver.co_hosted_federation(&id("example.com"), &id("stranger.test")));
    let peers: Vec<String> = resolver
        .co_hosted_peers(&id("example.com"))
        .iter()
        .map(|peer| peer.tenant_id.as_str().to_owned())
        .collect();
    assert_eq!(peers, vec!["rawkode.chat".to_owned()]);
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
    for peers in [&["example.com"][..], &["Rawkode.Chat"][..]] {
        assert!(
            TenantHostResolver::multi_tenant(
                fallback.clone(),
                &[tenant("example.com", "example.com", peers)],
            )
            .is_err(),
            "{peers:?} must be refused"
        );
    }
    // A single-tenant server federates with nobody.
    let single = TenantHostResolver::single_tenant(fallback);
    assert!(single.co_hosted_peers(&id("example.com")).is_empty());
    assert!(!single.co_hosted_federation(&id("example.com"), &id("rawkode.chat")));
}
