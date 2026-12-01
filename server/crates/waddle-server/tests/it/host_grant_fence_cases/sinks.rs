//! Protected effects and metadata of a managed room outside the join, the
//! archive and administration: each is decided from the canonical grants,
//! whatever role, affiliation or relationship the room actor, the legacy
//! stores or a deployment role still hold.

use std::sync::Arc;
use std::time::Duration;

use jid::{BareJid, Jid};
use waddle_extensions::host_tools::InvocationKind;
use waddle_extensions::PluginId;
use waddle_server::auth::session::Session;
use waddle_server::channel_space_links::ChannelSpaceLink;
use waddle_server::permissions::host_grant::RoomAffiliation;
use waddle_server::permissions::{Object, ObjectType, Relation, Subject, Tuple, WriteTuple};
use waddle_server::server::extension_host_adapter::{
    ExtensionHostAdapter, ExtensionHostAdapterError, ExtensionInvocation,
};
use waddle_server::space_identity::{space_jid_for_node, SpaceNode};
use waddle_server::test_support::{
    broadcast_room_system_message, extension_bot_groupchat_refusal, host_grant_read_still_admitted,
    persist_group_dm_member, persist_group_dm_member_in_room,
};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::stanza::{
    get, is_error, is_result, pubsub_items, result_payload, set, NS_PUBSUB,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::room_registry_actor::CreateRoom;
use waddle_xmpp::pubsub::{Affiliation, NodeConfig, PubSubItem};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};
use waddle_xmpp::xep::xep0272::{Muji, NS_MUJI};
use waddle_xmpp::xep::xep0402::{build_bookmark_element, Bookmark};
use waddle_xmpp::xep::xep0424::NS_MESSAGE_RETRACT;
use waddle_xmpp::xep::xep0425::NS_MESSAGE_MODERATE;
use waddle_xmpp::xep::xep0433::{build_search_request, parse_search_results, SearchRequest};
use waddle_xmpp::xep::xep_waddle_pin::NS_WADDLE_PIN_V0;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::minidom::Element;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::host_grant_support::{bare, OWNER, PEER, SENDER};
use super::{
    error_condition, join, ManagedRoom, CAROL, MUC, NS_DISCO_INFO, NS_MUC_ADMIN, REMOTE, SPACES,
};

const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
const DOMAIN: &str = "example.com";
const NODE_CHANNELS_LIST: &str = "urn:waddle:admin:channels:list:0";
const NODE_CHANNELS_DELETE: &str = "urn:waddle:admin:channels:delete:0";
const NODE_SPACES_LIST: &str = "urn:waddle:admin:spaces:list:0";
const NODE_SPACES_DELETE: &str = "urn:waddle:admin:spaces:delete:0";
/// A Space node no scope enrolls.
const PLAIN_SPACE: &str = "plain-space";
/// The extension the bot and host-adapter cases act for.
const PLUGIN: &str = "board";

fn attribute(name: &str) -> minidom::rxml::NcName {
    minidom::rxml::NcName::try_from(name).expect("valid XML attribute name")
}

fn moderate(target: &str) -> Element {
    Element::builder("moderate", NS_MESSAGE_MODERATE)
        .attr(attribute("id"), target)
        .append(Element::builder("retract", NS_MESSAGE_RETRACT).build())
        .build()
}

fn role_item(nick: &str, role: &str) -> Element {
    Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attribute("nick"), nick)
                .attr(attribute("role"), role)
                .build(),
        )
        .build()
}

fn pin_query() -> Element {
    Element::builder("query", NS_WADDLE_PIN_V0).build()
}

fn node_disco_info(node: &str) -> Element {
    Element::builder("query", NS_DISCO_INFO)
        .attr(attribute("node"), node)
        .build()
}

fn disco_items() -> Element {
    Element::builder("query", NS_DISCO_ITEMS).build()
}

fn pubsub_retract(node: &str, item_id: &str) -> Element {
    Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("retract", NS_PUBSUB)
                .attr(attribute("node"), node)
                .append(
                    Element::builder("item", NS_PUBSUB)
                        .attr(attribute("id"), item_id)
                        .build(),
                )
                .build(),
        )
        .build()
}

/// An XEP-0050 execution of the admin command `node` with `fields`.
fn admin_command(node: &str, fields: &[(&str, &str)]) -> Element {
    let mut command = Element::builder("command", NS_COMMANDS)
        .attr(attribute("node"), node)
        .attr(attribute("action"), "execute");
    if !fields.is_empty() {
        let form = fields.iter().fold(
            DataForm::new(FormType::Submit).add_field(Field::form_type(node)),
            |form, (var, value)| form.add_field(Field::text_single(*var, *value)),
        );
        command = command.append(form.to_element());
    }
    command.build()
}

/// The `jid` attributes of a disco#items result's items.
fn item_jids(reply: &xmpp_parsers::iq::Iq) -> Vec<String> {
    result_payload(reply)
        .map(|query| {
            query
                .children()
                .filter_map(|item| item.attr("jid").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The `name` attributes of a disco#items result's items: the item IDs,
/// the rooms' JIDs, of a Space node's listing.
fn item_names(reply: &xmpp_parsers::iq::Iq) -> Vec<String> {
    result_payload(reply)
        .map(|query| {
            query
                .children()
                .filter_map(|item| item.attr("name").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a disco#items result tells the count of its listing
/// (XEP-0059): `None` when it carries no `<set/>`.
fn tells_count(reply: &xmpp_parsers::iq::Iq) -> Option<bool> {
    let set = result_payload(reply)?
        .children()
        .find(|child| child.is("set", "http://jabber.org/protocol/rsm"))?;
    Some(set.children().any(|child| child.name() == "count"))
}

/// The Space node no scope enrolls, public, holding a bookmark of the
/// managed room and an item without a payload at the address of another
/// room, which is no room of the Space.
async fn plain_space_holding_the_managed_room(fixture: &ManagedRoom) {
    let room = fixture.room().clone();
    let spaces: BareJid = SPACES.parse().expect("Spaces service");
    let storage = &fixture.server.state.deps.protocol.pubsub_storage;
    storage
        .get_or_create_node(&spaces, PLAIN_SPACE)
        .await
        .expect("Space node");
    storage
        .update_node_config(&spaces, PLAIN_SPACE, &NodeConfig::spaces_public())
        .await
        .expect("Space configuration");
    let bookmark = PubSubItem::new(
        Some(room.to_string()),
        Some(build_bookmark_element(&Bookmark::new(room))),
    );
    storage
        .publish_item(&spaces, PLAIN_SPACE, &bookmark, None, false)
        .await
        .expect("the managed room's bookmark");
    let bare_item = PubSubItem::new(Some(format!("bare@{MUC}")), None);
    storage
        .publish_item(&spaces, PLAIN_SPACE, &bare_item, None, false)
        .await
        .expect("an item without a payload");
}

/// The `disco#items` query of the Space node no scope enrolls.
fn plain_space_items() -> Element {
    Element::builder("query", NS_DISCO_ITEMS)
        .attr(attribute("node"), PLAIN_SPACE)
        .build()
}

/// The `node` attributes of a disco#items result's items.
fn item_nodes(reply: &xmpp_parsers::iq::Iq) -> Vec<String> {
    result_payload(reply)
        .map(|query| {
            query
                .children()
                .filter_map(|item| item.attr("node").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `text` is the text of `element` or of any element below it.
fn mentions(element: &Element, text: &str) -> bool {
    element.text().trim() == text || element.children().any(|child| mentions(child, text))
}

/// Whether `client` receives a groupchat message from `room` whose body is
/// `body` within `wait`.
async fn receives_room_message(
    client: &mut WsXmppClient,
    room: &BareJid,
    body: &str,
    wait: Duration,
) -> bool {
    client
        .recv_matching_within(wait, |frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "message"
                    && element.attr("from") == Some(room.as_str())
                    && element
                        .children()
                        .any(|child| child.name() == "body" && child.text() == body)
            })
        })
        .await
        .is_ok()
}

/// Whether `client` receives a PubSub event of the node `node` within
/// `wait`.
async fn receives_node_event(client: &mut WsXmppClient, node: &str, wait: Duration) -> bool {
    client
        .recv_matching_within(wait, |frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "message"
                    && element.children().any(|event| {
                        event.name() == "event"
                            && event
                                .children()
                                .any(|items| items.attr("node") == Some(node))
                    })
            })
        })
        .await
        .is_ok()
}

/// Make `account` a community owner: an Owner affiliation on a Spaces node
/// no scope enrolls.
async fn community_owner(fixture: &ManagedRoom, account: &str) {
    let spaces: BareJid = SPACES.parse().expect("Spaces service");
    let storage = &fixture.server.state.deps.app_state.pubsub_storage;
    storage
        .get_or_create_node(&spaces, PLAIN_SPACE)
        .await
        .expect("plain Space node");
    storage
        .update_node_config(&spaces, PLAIN_SPACE, &NodeConfig::spaces_public())
        .await
        .expect("plain Space configuration");
    storage
        .set_affiliation(&spaces, PLAIN_SPACE, &bare(account), Affiliation::Owner)
        .await
        .expect("community owner");
}

/// Register the admin channel and Space commands on the fixture's state, as
/// a deployment's startup does.
async fn register_admin_commands(fixture: &ManagedRoom) {
    let state = &fixture.server.state;
    waddle_server::admin::spaces::register(
        &state.deps.protocol.command_registry,
        Arc::clone(&state.deps.app_state),
    )
    .await;
    waddle_server::admin::channels::register(
        &state.deps.protocol.command_registry,
        Arc::clone(&state.deps.app_state),
        Arc::clone(state),
        Arc::clone(&state.deps.protocol.connection_registry),
        Arc::clone(&state.deps.protocol.sm_session_registry),
        None,
    )
    .await;
}

fn invocation(account: &str) -> ExtensionInvocation {
    let localpart = account.split('@').next().expect("account localpart");
    let domain = account.split('@').nth(1).expect("account domain");
    ExtensionInvocation {
        tenant_id: waddle_broker_core::identity::TenantId::parse(domain).expect("tenant id"),
        session: Some(Session::new(account, localpart, localpart)),
        actor_jid: format!("{account}/extension")
            .parse()
            .expect("invoking resource"),
        plugin_id: PluginId::try_new(PLUGIN).expect("plugin id"),
        source_room: None,
        kind: InvocationKind::Command,
        provider_room_grants: Vec::new(),
    }
}

/// A Muji presence of the occupant `nick` of `room`.
fn muji_presence(room: &BareJid, nick: &str) -> String {
    String::from(
        &Element::builder("presence", "jabber:client")
            .attr(attribute("to"), format!("{room}/{nick}"))
            .append(Muji::preparing().to_element())
            .build(),
    )
}

/// The next presence `client` receives from the occupant `nick` of `room`
/// that carries a Muji element or an error, within `wait`.
async fn muji_or_error_from(
    client: &mut WsXmppClient,
    room: &BareJid,
    nick: &str,
    wait: Duration,
) -> Option<Element> {
    let occupant = format!("{room}/{nick}");
    let frame = client
        .recv_matching_within(wait, |frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence"
                    && element.attr("from") == Some(occupant.as_str())
                    && (element.attr("type") == Some("error") || element.has_child("muji", NS_MUJI))
            })
        })
        .await
        .ok()?;
    frame.parse().ok()
}
