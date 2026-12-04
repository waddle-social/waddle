//! Per-tenant quotas of the tenant manifest's `quotas` block: a tenant at a
//! limit is refused with the error its protocol defines, and a tenant at
//! its limit does not affect the tenant beside it.
//!
//! The server hosts two tenants: `example.com` (the default tenant, MUC
//! service `muc.example.com`) and `rawkode.chat` (served at
//! `waddle.rawkode.chat`). Every client connects to the one WebSocket
//! endpoint and is routed to its tenant by the HTTP `Host` of its upgrade.
//! `example.com` is the tenant whose manifest sets a limit; `rawkode.chat`
//! sets none, and is driven past the limit first so that its usage would
//! show if it were counted for `example.com`.
//!
//! - `maxConcurrentConnections`: a session bound over the limit is refused
//!   with the RFC 6120 §4.9.3.17 stream error `<resource-constraint/>`, and
//!   a slot frees when a session ends.
//! - `maxRooms`: a MUC join that would create a room over the limit is
//!   answered with a `wait` `<resource-constraint/>` presence error
//!   (XEP-0045 leaves room limits to the service), a join of an existing
//!   room is not a creation, and so is not refused, and `channels:create`
//!   answers the same condition.
//! - `maxStorageBytes`: an upload slot request that would take the tenant's
//!   uploads past the limit is answered with the XEP-0363 §4 quota error,
//!   `wait` `<resource-constraint/>`, counting the slots already granted.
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
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{
    make_server_owner, router, seed_local_account, websocket_state_with_tenants, WebSocketState,
};
use waddle_ws_test_support::WsXmppClient;

const PASSWORD: &str = "correct horse battery staple";
const LIMITED_DOMAIN: &str = "example.com";
const LIMITED_HOST: &str = "example.com";
const OPEN_DOMAIN: &str = "rawkode.chat";
const OPEN_HOST: &str = "waddle.rawkode.chat";
const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
const NS_DATA: &str = "jabber:x:data";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
const NS_STREAMS: &str = "urn:ietf:params:xml:ns:xmpp-streams";
const NS_UPLOAD: &str = "urn:xmpp:http:upload:0";
const NODE_CHANNELS_CREATE: &str = "urn:waddle:admin:channels:create:0";

/// How long a case waits for something that should arrive.
const ARRIVES: Duration = Duration::from_secs(10);

/// Manifests as the operator writes them: the limited tenant's `quotas`
/// block is JSON, exactly as a `WaddleTenant` projects it.
fn manifests(quotas: &str) -> Vec<TenantManifestSpec> {
    let limited = format!(
        r#"{{"tenantId":"{LIMITED_DOMAIN}","hostnames":["{LIMITED_HOST}"],"owners":["alice"],"quotas":{quotas}}}"#
    );
    let open =
        format!(r#"{{"tenantId":"{OPEN_DOMAIN}","hostnames":["{OPEN_HOST}"],"owners":["bob"]}}"#);
    [limited, open]
        .iter()
        .map(|manifest| serde_json::from_str(manifest).expect("tenant manifest"))
        .collect()
}

/// The two-tenant server, serving its WebSocket endpoint behind the strict
/// `Host` routing production mounts it under.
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

impl Server {
    async fn start(quotas: &str) -> Self {
        let state = websocket_state_with_tenants(&manifests(quotas)).await;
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
        for account in [
            format!("alice@{LIMITED_DOMAIN}"),
            format!("bob@{OPEN_DOMAIN}"),
        ] {
            make_server_owner(&state, &account).await;
        }
        Self {
            state,
            url: format!("ws://{address}/ws"),
            task,
        }
    }

    /// `localpart@domain` bound at `resource`, reached at `host`, or the
    /// frame that answered the bind instead of a bound JID.
    async fn connect(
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

    async fn client(&self, host: &str, domain: &str, localpart: &str, resource: &str) -> Client {
        self.connect(host, domain, localpart, resource)
            .await
            .expect("authenticated client")
    }

    async fn limited(&self, localpart: &str, resource: &str) -> Client {
        self.client(LIMITED_HOST, LIMITED_DOMAIN, localpart, resource)
            .await
    }

    async fn open(&self, localpart: &str, resource: &str) -> Client {
        self.client(OPEN_HOST, OPEN_DOMAIN, localpart, resource)
            .await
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

    /// Join `room` as `nick` and return the room's answer: the refusal from
    /// that occupant address, or the joiner's own presence (status 110). A
    /// room the join created is unlocked.
    async fn join(&mut self, room: &str, nick: &str) -> Element {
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

    async fn iq(&mut self, type_: &str, to: &str, id: &str, payload: Element) -> Element {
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

    /// An XEP-0363 slot request for `size` bytes, to the upload service of
    /// `domain`.
    async fn slot(&mut self, domain: &str, id: &str, size: u64) -> Element {
        let request = Element::builder("request", NS_UPLOAD)
            .attr(attr!("filename"), "note.bin")
            .attr(attr!("size"), size.to_string())
            .attr(attr!("content-type"), "application/octet-stream")
            .build();
        self.iq("get", &["upload.", domain].concat(), id, request)
            .await
    }

    /// `channels:create` for a channel called `name`, to `domain`.
    async fn create_channel(&mut self, domain: &str, id: &str, name: &str) -> Element {
        let field = |var: &str, value: &str| {
            Element::builder("field", NS_DATA)
                .attr(attr!("var"), var)
                .append(Element::builder("value", NS_DATA).append(value).build())
                .build()
        };
        let form = Element::builder("x", NS_DATA)
            .attr(attr!("type"), "submit")
            .append(field("FORM_TYPE", NODE_CHANNELS_CREATE))
            .append(field("name", name))
            .build();
        let command = Element::builder("command", NS_COMMANDS)
            .attr(attr!("node"), NODE_CHANNELS_CREATE)
            .attr(attr!("action"), "execute")
            .append(form)
            .build();
        self.iq("set", domain, id, command).await
    }
}

fn statuses(presence: &Element) -> Vec<String> {
    presence
        .children()
        .filter(|child| child.is("x", "http://jabber.org/protocol/muc#user"))
        .flat_map(Element::children)
        .filter(|child| child.name() == "status")
        .filter_map(|status| status.attr("code").map(str::to_owned))
        .collect()
}

/// The stanza error of `stanza`: its type and its defined condition.
fn stanza_error(stanza: &Element) -> Option<(String, String)> {
    let error = stanza.children().find(|child| child.name() == "error")?;
    let condition = error
        .children()
        .find(|child| child.ns() == NS_STANZAS && child.name() != "text")?;
    Some((error.attr("type")?.to_owned(), condition.name().to_owned()))
}

fn is_result(iq: &Element) -> bool {
    iq.attr("type") == Some("result")
}

/// A refused bind is answered by a stream error, not a bound JID.
fn assert_resource_constraint_stream_error(refusal: &str) {
    let error: Element = refusal.parse().expect("the stream error frame");
    assert_eq!(error.name(), "error", "{refusal}");
    assert!(
        error
            .children()
            .any(|child| child.is("resource-constraint", NS_STREAMS)),
        "expected <resource-constraint/>: {refusal}"
    );
}

#[tokio::test]
async fn connection_quota_refuses_the_session_over_the_limit() {
    let server = Server::start(r#"{"maxConcurrentConnections":2}"#).await;

    // The tenant beside it is far past the limit, and counts for nothing.
    let mut open_clients = Vec::new();
    for resource in ["a", "b", "c", "d"] {
        open_clients.push(server.open("bob", resource).await);
    }

    let first = server.limited("alice", "one").await;
    let _second = server.limited("alice", "two").await;
    let refusal = server
        .connect(LIMITED_HOST, LIMITED_DOMAIN, "alice", "three")
        .await
        .err()
        .expect("a third session of the tenant is refused");
    let frame = refusal
        .split_once("No JID in bind response: ")
        .map(|(_, frame)| frame)
        .unwrap_or_else(|| panic!("the bind was answered with a JID: {refusal}"));
    assert_resource_constraint_stream_error(frame);

    // The tenant at its limit does not affect the other tenant.
    let _fifth = server.open("bob", "e").await;

    // A session that ends frees its slot.
    drop(first);
    let mut admitted = None;
    for _ in 0..50 {
        match server
            .connect(LIMITED_HOST, LIMITED_DOMAIN, "alice", "again")
            .await
        {
            Ok(client) => {
                admitted = Some(client);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(
        admitted.is_some(),
        "the freed slot was never admitted again"
    );
    drop(open_clients);
}

#[tokio::test]
async fn connection_quota_counts_each_tenant_on_its_own() {
    let server = Server::start(r#"{"maxConcurrentConnections":1}"#).await;

    // The tenant's one session is admitted although the other tenant holds
    // more sessions than the limit allows.
    let mut open_clients = Vec::new();
    for resource in ["a", "b", "c"] {
        open_clients.push(server.open("bob", resource).await);
    }
    let _limited = server.limited("alice", "one").await;
    assert_eq!(
        server
            .state
            .deps
            .app_state
            .tenant_connections
            .open_count(&waddle_broker_core::identity::TenantId::parse(OPEN_DOMAIN).expect("id")),
        3
    );
}

#[tokio::test]
async fn room_quota_refuses_the_room_created_over_the_limit() {
    let server = Server::start(r#"{"maxRooms":2}"#).await;

    // The tenant beside it holds more rooms than the limit allows.
    let mut bob = server.open("bob", "web").await;
    for room in ["one", "two", "three"] {
        let own = bob.join(&format!("{room}@muc.{OPEN_DOMAIN}"), "bob").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
    }

    let mut alice = server.limited("alice", "desk").await;
    for room in ["one", "two"] {
        let own = alice
            .join(&format!("{room}@muc.{LIMITED_DOMAIN}"), "alice")
            .await;
        assert_eq!(own.attr("type"), None, "{own:?}");
    }

    // A third room of the tenant is refused.
    let refused = alice
        .join(&format!("three@muc.{LIMITED_DOMAIN}"), "alice")
        .await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );

    // Joining a room that exists creates nothing, whatever the count.
    let mut carol = server.limited("carol", "phone").await;
    let own = carol
        .join(&format!("one@muc.{LIMITED_DOMAIN}"), "carol")
        .await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    // The other tenant still creates rooms.
    let own = bob.join(&format!("four@muc.{OPEN_DOMAIN}"), "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
}

#[tokio::test]
async fn room_quota_refuses_the_channel_created_over_the_limit() {
    let server = Server::start(r#"{"maxRooms":2}"#).await;

    let mut bob = server.open("bob", "web").await;
    for (id, name) in [("c1", "red"), ("c2", "green"), ("c3", "blue")] {
        let answer = bob.create_channel(OPEN_DOMAIN, id, name).await;
        assert!(is_result(&answer), "{answer:?}");
    }

    let mut alice = server.limited("alice", "desk").await;
    for (id, name) in [("c1", "red"), ("c2", "green")] {
        let answer = alice.create_channel(LIMITED_DOMAIN, id, name).await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let refused = alice.create_channel(LIMITED_DOMAIN, "c3", "blue").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );

    // Channels count against the limit of rooms a join may create.
    let refused = alice
        .join(&format!("lounge@muc.{LIMITED_DOMAIN}"), "alice")
        .await;
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );
}

#[tokio::test]
async fn storage_quota_refuses_the_upload_slot_over_the_limit() {
    let server = Server::start(r#"{"maxStorageBytes":100}"#).await;

    // The tenant beside it holds more upload storage than the limit allows.
    let mut bob = server.open("bob", "web").await;
    for id in ["b1", "b2", "b3"] {
        let answer = bob.slot(OPEN_DOMAIN, id, 60).await;
        assert!(is_result(&answer), "{answer:?}");
    }

    let mut alice = server.limited("alice", "desk").await;
    let answer = alice.slot(LIMITED_DOMAIN, "a1", 60).await;
    assert!(is_result(&answer), "{answer:?}");

    // Slots count when granted: 60 and 60 overshoot 100.
    let refused = alice.slot(LIMITED_DOMAIN, "a2", 60).await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );
    // The error carries no <retry/>: nothing says when the quota frees.
    let error = refused
        .children()
        .find(|child| child.name() == "error")
        .expect("the error");
    assert!(
        !error.children().any(|child| child.is("retry", NS_UPLOAD)),
        "{refused:?}"
    );

    // Exactly at the limit is admitted, one byte more is not.
    let answer = alice.slot(LIMITED_DOMAIN, "a3", 40).await;
    assert!(is_result(&answer), "{answer:?}");
    let refused = alice.slot(LIMITED_DOMAIN, "a4", 1).await;
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );

    // The other tenant is not at its (absent) limit.
    let answer = bob.slot(OPEN_DOMAIN, "b4", 60).await;
    assert!(is_result(&answer), "{answer:?}");
}

#[tokio::test]
async fn tenants_without_quotas_are_not_limited() {
    let server = Server::start("{}").await;
    let mut alice = server.limited("alice", "desk").await;
    for (index, room) in ["one", "two", "three"].iter().enumerate() {
        let own = alice
            .join(&format!("{room}@muc.{LIMITED_DOMAIN}"), "alice")
            .await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let answer = alice
            .slot(LIMITED_DOMAIN, &format!("slot-{index}"), 1_000_000)
            .await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let _second = server.limited("alice", "two").await;
    let _third = server.limited("alice", "three").await;
}
