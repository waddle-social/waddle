//! XEP-0503 (v0.3.0): a Space's links to rooms on other servers
//! (docs/planning/remote-rooms-in-spaces.md, ADR-0020 D4).
//!
//! XEP-0503 lets a Space list children on any service. An item naming a
//! room off this tenant's MUC service is a link: a XEP-0402 `<conference/>`
//! that places nothing, grants nothing, and is changed on the Space's
//! authority alone. The server stores the room's name and nothing else, and
//! refuses a link to any service of this deployment, to a domain it does
//! not federate with, or beyond a Space's link allowance.
//!
//! The cases drive the production router over a loopback WebSocket against
//! an in-memory state that federates with `rooms.kelp.test` only.
#![cfg(feature = "test-support")]

#[path = "ws_loopback_support/mod.rs"]
mod ws_loopback_support;

use jid::BareJid;
use waddle_s2s::test_support::routing::transport::{Pki, Spec};
use waddle_server::permissions::{Object, ObjectType, Relation, Subject, Tuple, WriteTuple};
use waddle_server::test_support::{
    websocket_state_with_federation_and_database_pubsub, websocket_state_with_test_spaces_service,
    WebSocketState,
};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::stanza::{
    is_error, is_result, pubsub_publish, pubsub_retract, result_payload, set,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::pubsub::{Affiliation, NodeConfig, StoredItem};
use waddle_xmpp::xep::xep0402::NS_BOOKMARKS2;
use ws_loopback_support::Loopback;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::stanza_error::DefinedCondition;

const SPACES: &str = "spaces.example.com";
const NS_PUBSUB_ERRORS: &str = "http://jabber.org/protocol/pubsub#errors";
/// The one remote MUC service the state federates with.
const KELP: &str = "rooms.kelp.test";
const LAB: &str = "lab@rooms.kelp.test";
const SPACE: &str = "friends";
const OTHER_SPACE: &str = "neighbours";
/// The Space link allowance the server enforces.
const MAX_LINKS: usize = 100;

struct Fixture {
    server: Loopback,
}

impl Fixture {
    /// A state federating with [`KELP`], whose Spaces [`SPACE`] and
    /// [`OTHER_SPACE`] `olive` owns, and where `mallory` owns nothing.
    async fn start() -> Self {
        // The S2S fixture names test domains only; the configuration's own
        // domain stands in for the loopback server's, which it never checks.
        let pki = Pki::new();
        let config = Spec::new("waddle.test", KELP)
            .load(&pki)
            .await
            .expect("a valid S2S configuration");
        Self::on(websocket_state_with_federation_and_database_pubsub(&config).await).await
    }

    /// The same, on a state that does not federate.
    async fn without_federation() -> Self {
        Self::on(websocket_state_with_test_spaces_service().await).await
    }

    async fn on(state: std::sync::Arc<WebSocketState>) -> Self {
        let server = Loopback::serve(state).await;
        let olive = server.account("olive").await;
        server.account("mallory").await;
        let spaces: BareJid = SPACES.parse().expect("Spaces service");
        for node in [SPACE, OTHER_SPACE] {
            server
                .state
                .deps
                .protocol
                .pubsub_storage
                .get_or_create_node(&spaces, node)
                .await
                .expect("Space node");
            server
                .state
                .deps
                .protocol
                .pubsub_storage
                .update_node_config(&spaces, node, &NodeConfig::spaces_public())
                .await
                .expect("Space node configuration");
            server
                .state
                .deps
                .app_state
                .permission_actor
                .ask(WriteTuple {
                    tuple: Tuple::new(
                        Object::new(ObjectType::Space, node),
                        Relation::new("owner"),
                        Subject::user(olive.as_str()),
                    ),
                })
                .await
                .expect("Space owner");
        }
        Self { server }
    }

    async fn olive(&self) -> WsXmppClient {
        self.server.client("olive", "laptop").await
    }
}

fn conference(name: Option<&str>) -> xmpp_parsers::minidom::ElementBuilder {
    let builder = Element::builder("conference", NS_BOOKMARKS2);
    match name {
        Some(name) => builder.attr(minidom::rxml::xml_ncname!("name").to_owned(), name),
        None => builder,
    }
}

fn publish(id: &str, node: &str, item_id: &str, payload: Element) -> Iq {
    set(id, SPACES, pubsub_publish(node, item_id, payload))
}

fn link(id: &str, node: &str, room: &str) -> Iq {
    publish(id, node, room, conference(Some("Lab")).build())
}

/// The items the Space `node` holds.
async fn items(fixture: &Fixture, node: &str) -> Vec<StoredItem> {
    let spaces: BareJid = SPACES.parse().expect("Spaces service");
    fixture
        .server
        .state
        .deps
        .protocol
        .pubsub_storage
        .get_items(&spaces, node, None, &[])
        .await
        .expect("Space items")
}

/// Whether `reply` is a `<bad-request/>` with the PubSub `invalid-payload`
/// condition (XEP-0060 "Bad Payload").
fn is_invalid_payload(reply: &Iq) -> bool {
    matches!(reply, Iq::Error { error, .. }
        if error.defined_condition == DefinedCondition::BadRequest
            && error.other.as_ref().is_some_and(|other| other.is("invalid-payload", NS_PUBSUB_ERRORS)))
}

/// Whether `reply` is a plain `<not-acceptable/>`.
fn is_not_acceptable(reply: &Iq) -> bool {
    matches!(reply, Iq::Error { error, .. }
        if error.defined_condition == DefinedCondition::NotAcceptable && error.other.is_none())
}

#[tokio::test]
async fn a_space_owner_links_a_room_elsewhere_and_only_its_name_is_kept() {
    let fixture = Fixture::start().await;
    let mut olive = fixture.olive().await;

    let payload = conference(Some("  Lab  "))
        .attr(minidom::rxml::xml_ncname!("autojoin").to_owned(), "true")
        .append(
            Element::builder("nick", NS_BOOKMARKS2)
                .append("olive")
                .build(),
        )
        .append(
            Element::builder("password", NS_BOOKMARKS2)
                .append("secret")
                .build(),
        )
        .append(
            Element::builder("extensions", NS_BOOKMARKS2)
                .append(Element::builder("state", "urn:example:state").build())
                .build(),
        )
        .build();
    let reply = round_trip(&mut olive, publish("link", SPACE, LAB, payload)).await;
    assert!(is_result(&reply), "the link must be accepted: {reply:?}");

    let listed = items(&fixture, SPACE).await;
    assert_eq!(listed.len(), 1, "the Space lists {listed:?}");
    assert_eq!(listed[0].id, LAB);
    let stored: Element = listed[0]
        .payload_xml
        .as_deref()
        .expect("a payload")
        .parse()
        .expect("payload XML");
    assert!(stored.is("conference", NS_BOOKMARKS2), "{stored:?}");
    assert_eq!(stored.attr("name"), Some("Lab"));
    assert_eq!(stored.attr("autojoin"), None, "a link joins nobody");
    assert_eq!(
        stored.children().count(),
        0,
        "no password, nick or extension is kept: {stored:?}"
    );

    // A link places nothing: the room gets no channel-space link.
    let room: BareJid = LAB.parse().expect("room");
    assert!(fixture
        .server
        .state
        .deps
        .app_state
        .channel_space_link_store
        .get(&room)
        .await
        .expect("channel-space link lookup")
        .is_none());
}

#[tokio::test]
async fn a_room_linked_from_two_spaces_stays_in_both_and_is_retracted_from_one() {
    let fixture = Fixture::start().await;
    let mut olive = fixture.olive().await;

    assert!(is_result(
        &round_trip(&mut olive, link("a", SPACE, LAB)).await
    ));
    assert!(is_result(
        &round_trip(&mut olive, link("b", OTHER_SPACE, LAB)).await
    ));
    assert_eq!(items(&fixture, SPACE).await.len(), 1);
    assert_eq!(items(&fixture, OTHER_SPACE).await.len(), 1);

    let reply = round_trip(&mut olive, set("drop", SPACES, pubsub_retract(SPACE, LAB))).await;
    assert!(is_result(&reply), "the link must be retracted: {reply:?}");
    assert!(items(&fixture, SPACE).await.is_empty());
    assert_eq!(items(&fixture, OTHER_SPACE).await.len(), 1);
}

#[tokio::test]
async fn only_the_spaces_owner_links_a_room() {
    let fixture = Fixture::start().await;
    let mut mallory = fixture.server.client("mallory", "laptop").await;

    let reply = round_trip(&mut mallory, link("link", SPACE, LAB)).await;
    assert!(
        is_error(&reply, DefinedCondition::Forbidden),
        "a stranger must not link a room: {reply:?}"
    );
}

#[tokio::test]
async fn a_malformed_link_is_a_bad_payload() {
    let fixture = Fixture::start().await;
    let mut olive = fixture.olive().await;

    // No room: a bare service address.
    let reply = round_trip(
        &mut olive,
        publish("bare", SPACE, KELP, conference(None).build()),
    )
    .await;
    assert!(is_invalid_payload(&reply), "{reply:?}");

    // Not a `<conference/>`.
    let reply = round_trip(
        &mut olive,
        publish(
            "other",
            SPACE,
            LAB,
            Element::builder("note", "urn:example:note").build(),
        ),
    )
    .await;
    assert!(is_invalid_payload(&reply), "{reply:?}");

    // A spelling the JID parser would fold is no link, and is refused as
    // any non-canonical Space item id is.
    let reply = round_trip(&mut olive, link("folded", SPACE, "Lab@rooms.kelp.test")).await;
    assert!(is_error(&reply, DefinedCondition::BadRequest), "{reply:?}");
    assert!(items(&fixture, SPACE).await.is_empty());
}

#[tokio::test]
async fn a_link_to_this_deployment_or_an_unfederated_domain_is_not_acceptable() {
    let fixture = Fixture::start().await;
    let mut olive = fixture.olive().await;

    // An account here is no room.
    let reply = round_trip(&mut olive, link("account", SPACE, "mallory@example.com")).await;
    assert!(is_not_acceptable(&reply), "{reply:?}");
    // Nor is a service of this deployment other than its own MUC service.
    let reply = round_trip(&mut olive, link("service", SPACE, "x@spaces.example.com")).await;
    assert!(is_not_acceptable(&reply), "{reply:?}");
    // A domain this server does not federate with.
    let reply = round_trip(
        &mut olive,
        link("stranger", SPACE, "lab@rooms.stranger.test"),
    )
    .await;
    assert!(is_not_acceptable(&reply), "{reply:?}");
    assert!(items(&fixture, SPACE).await.is_empty());
}

#[tokio::test]
async fn no_room_is_linked_while_the_server_does_not_federate() {
    let fixture = Fixture::without_federation().await;
    let mut olive = fixture.olive().await;

    let reply = round_trip(&mut olive, link("link", SPACE, LAB)).await;
    assert!(is_not_acceptable(&reply), "{reply:?}");
}

#[tokio::test]
async fn a_space_holds_a_bounded_number_of_links() {
    let fixture = Fixture::start().await;
    let mut olive = fixture.olive().await;

    for index in 0..MAX_LINKS {
        let room = format!("room{index}@{KELP}");
        let reply = round_trip(&mut olive, link(&format!("l{index}"), SPACE, &room)).await;
        assert!(is_result(&reply), "link {index} refused: {reply:?}");
    }
    let reply = round_trip(&mut olive, link("over", SPACE, LAB)).await;
    assert!(is_not_acceptable(&reply), "{reply:?}");

    // Republishing a link the Space holds is no further link.
    let reply = round_trip(&mut olive, link("again", SPACE, &format!("room0@{KELP}"))).await;
    assert!(is_result(&reply), "{reply:?}");
    assert_eq!(items(&fixture, SPACE).await.len(), MAX_LINKS);
}

#[tokio::test]
async fn a_room_of_this_servers_own_service_is_placed_not_linked() {
    let fixture = Fixture::start().await;
    fixture.server.channel("here", false).await;
    let mut olive = fixture.olive().await;

    // Olive runs the Space but not the channel: placing it needs authority
    // over the channel, which a link never asks for.
    let reply = round_trip(&mut olive, link("place", SPACE, "here@muc.example.com")).await;
    assert!(
        is_error(&reply, DefinedCondition::Forbidden),
        "a channel here must not be listed as a link: {reply:?}"
    );
    assert!(items(&fixture, SPACE).await.is_empty());
}

#[tokio::test]
async fn the_admin_space_list_counts_links_apart_from_channels() {
    const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
    const NS_DATA: &str = "jabber:x:data";
    const SPACES_LIST: &str = "urn:waddle:admin:spaces:list:0";
    let fixture = Fixture::start().await;
    // A community owner: the owner of a node of the Spaces service.
    let spaces: BareJid = SPACES.parse().expect("Spaces service");
    let olive_jid: BareJid = "olive@example.com".parse().expect("olive");
    fixture
        .server
        .state
        .deps
        .protocol
        .pubsub_storage
        .set_affiliation(&spaces, SPACE, &olive_jid, Affiliation::Owner)
        .await
        .expect("Space owner affiliation");
    // As startup does: the admin commands serve on the state's registry.
    waddle_server::admin::spaces::register(
        &fixture.server.state.deps.protocol.command_registry,
        std::sync::Arc::clone(&fixture.server.state.deps.app_state),
    )
    .await;
    let mut olive = fixture.olive().await;
    assert!(is_result(
        &round_trip(&mut olive, link("link", SPACE, LAB)).await
    ));

    let form = Element::builder("x", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(
            Element::builder("field", NS_DATA)
                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                .append(
                    Element::builder("value", NS_DATA)
                        .append(SPACES_LIST)
                        .build(),
                )
                .build(),
        )
        .build();
    let command = Element::builder("command", NS_COMMANDS)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), SPACES_LIST)
        .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
        .append(form)
        .build();
    let reply = round_trip(
        &mut olive,
        set("list", ws_loopback_support::DOMAIN, command),
    )
    .await;
    let payload = result_payload(&reply).unwrap_or_else(|| panic!("spaces:list: {reply:?}"));
    let field = |item: &Element, var: &str| {
        item.children()
            .find(|field| field.is("field", NS_DATA) && field.attr("var") == Some(var))
            .and_then(|field| field.get_child("value", NS_DATA))
            .map(Element::text)
    };
    let row = payload
        .get_child("x", NS_DATA)
        .expect("a result form")
        .children()
        .find(|item| {
            item.is("item", NS_DATA) && field(item, "space_node").as_deref() == Some(SPACE)
        })
        .unwrap_or_else(|| panic!("no row for {SPACE}: {payload:?}"));
    assert_eq!(field(row, "link_count").as_deref(), Some("1"));
    assert_eq!(field(row, "channel_count").as_deref(), Some("0"));
}
