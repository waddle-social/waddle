//! A tenant whose manifest declares no rooms (`rooms: []`) is identity only:
//! it has accounts and JIDs, and its MUC and Spaces services do not exist.
//! Their domains are withheld (`destination::ServedDomains`): a join, a room
//! created by joining, and any request to them is answered as for a domain
//! no server serves (`remote-server-not-found`), whether it comes from the
//! tenant's own accounts or from an account of another tenant of the
//! process, and the tenant's server domain lists neither service. A tenant
//! with the built-in rooms is unaffected.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use minidom::Element;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::make_deployment_owner;
use waddle_xmpp::muc::RoomRegistry;

use crate::co_hosted_tenant_federation::{statuses, Client, Server};

const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";

const IDENTITY_ROOMS: [&str; 2] = [
    "chat@muc.rawkode.academy",
    "announcements@muc.rawkode.academy",
];

fn tenant(tenant_id: &str, identity_only: bool) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        admins: vec![format!("admin@{tenant_id}")],
        hostnames: vec![tenant_id.to_owned()],
        rooms: identity_only.then(Vec::new),
        ..Default::default()
    }
}

/// `example.com` (the default tenant) and `stranger.test` with the built-in
/// rooms, and the identity-only `rawkode.academy`.
async fn hosting() -> Server {
    Server::start(&[
        tenant("example.com", false),
        tenant("rawkode.academy", true),
        tenant("stranger.test", false),
    ])
    .await
}

async fn identity_account(server: &Server) -> Client {
    server
        .client("rawkode.academy", "rawkode.academy", "rawkode", "web")
        .await
}

async fn stranger(server: &Server) -> Client {
    server
        .client("stranger.test", "stranger.test", "visitor", "web")
        .await
}

/// The defined condition of an error stanza.
fn condition(stanza: &Element) -> Option<String> {
    stanza
        .get_child("error", "jabber:client")?
        .children()
        .find(|child| child.ns() == NS_STANZAS && child.name() != "text")
        .map(|child| child.name().to_owned())
}

fn query(ns: &str) -> Element {
    Element::builder("query", ns).build()
}

fn items_query(node: &str) -> Element {
    Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("items", NS_PUBSUB)
                .attr(attr!("node"), node)
                .build(),
        )
        .build()
}

/// The JIDs a `disco#items` result lists.
fn listed(result: &Element) -> Vec<String> {
    result
        .get_child("query", NS_DISCO_ITEMS)
        .into_iter()
        .flat_map(Element::children)
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

async fn no_room_exists(server: &Server) {
    let registry = RoomRegistry::wrap(server.state.deps.protocol.room_registry.clone());
    for room in IDENTITY_ROOMS {
        let actor = registry
            .get_room(room.parse().expect("a room JID"))
            .await
            .expect("the room registry answers");
        assert!(actor.is_none(), "no room {room} was created");
    }
}

/// A join, and each request a client makes of a MUC or Spaces service, is
/// refused as at a domain with no server.
async fn assert_services_absent(client: &mut Client, tag: &str) {
    for room in IDENTITY_ROOMS {
        let answer = client.join(room, "rawkode").await;
        assert_eq!(answer.attr("type"), Some("error"), "{tag}: {answer:?}");
        assert_eq!(
            condition(&answer).as_deref(),
            Some("remote-server-not-found"),
            "{tag}: {answer:?}"
        );
        assert!(
            !statuses(&answer).contains(&"201".to_owned()),
            "{tag}: no room is created"
        );
    }
    let requests = [
        ("muc.rawkode.academy", query(NS_DISCO_INFO)),
        ("muc.rawkode.academy", query(NS_DISCO_ITEMS)),
        ("chat@muc.rawkode.academy", query(NS_DISCO_INFO)),
        ("spaces.rawkode.academy", query(NS_DISCO_ITEMS)),
        ("spaces.rawkode.academy", items_query("general")),
    ];
    for (index, (to, payload)) in requests.into_iter().enumerate() {
        let id = format!("{tag}-{index}");
        let answer = client.iq("get", to, &id, payload).await;
        assert_eq!(answer.attr("type"), Some("error"), "{tag} {to}: {answer:?}");
        assert_eq!(
            condition(&answer).as_deref(),
            Some("remote-server-not-found"),
            "{tag} {to}: {answer:?}"
        );
    }
}

#[tokio::test]
async fn the_tenants_own_account_reaches_no_muc_or_spaces_service() {
    let server = hosting().await;
    let mut account = identity_account(&server).await;

    assert_services_absent(&mut account, "own").await;
    no_room_exists(&server).await;
}

#[tokio::test]
async fn an_account_of_another_tenant_reaches_no_muc_or_spaces_service() {
    let server = hosting().await;
    let mut guest = stranger(&server).await;

    assert_services_absent(&mut guest, "guest").await;
    no_room_exists(&server).await;
}

#[tokio::test]
async fn the_server_domain_lists_no_muc_or_spaces_service() {
    let server = hosting().await;
    let mut account = identity_account(&server).await;
    let own = account
        .iq("get", "rawkode.academy", "own-items", query(NS_DISCO_ITEMS))
        .await;
    assert_eq!(own.attr("type"), Some("result"), "{own:?}");
    let own = listed(&own);
    assert!(
        own.contains(&"upload.rawkode.academy".to_owned()),
        "{own:?}"
    );
    assert!(!own.contains(&"muc.rawkode.academy".to_owned()), "{own:?}");
    assert!(
        !own.contains(&"spaces.rawkode.academy".to_owned()),
        "{own:?}"
    );

    // Another tenant's account is answered as a remote peer is.
    let mut guest = stranger(&server).await;
    let remote = guest
        .iq(
            "get",
            "rawkode.academy",
            "guest-items",
            query(NS_DISCO_ITEMS),
        )
        .await;
    assert_eq!(remote.attr("type"), Some("result"), "{remote:?}");
    let remote = listed(&remote);
    assert!(remote.is_empty(), "{remote:?}");
}

#[tokio::test]
async fn a_tenant_with_rooms_is_unaffected() {
    let server = hosting().await;
    let mut account = stranger(&server).await;
    let items = account
        .iq("get", "stranger.test", "items", query(NS_DISCO_ITEMS))
        .await;
    let items = listed(&items);
    assert!(items.contains(&"muc.stranger.test".to_owned()), "{items:?}");
    assert!(
        items.contains(&"spaces.stranger.test".to_owned()),
        "{items:?}"
    );

    // An owner of the default tenant, which has the built-in rooms, creates
    // a room of its MUC service by joining it.
    make_deployment_owner(&server.state, "alice").await;
    let mut owner = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    let own = owner.join("lounge@muc.example.com", "alice").await;
    assert_ne!(own.attr("type"), Some("error"), "{own:?}");
    assert!(statuses(&own).contains(&"201".to_owned()), "{own:?}");
}
