//! The private event workspace of a managed room: the XEP-0060 storage a
//! session addresses to the room's JID. It is decided from the room's
//! canonical grants (`read` to retrieve it, `send_message` to write one's
//! own objects, `manage` for the organizer's), whatever affiliation the
//! room actor's list still mirrors, and fails closed while the grants
//! cannot be read. A room no enrolled scope manages keeps deciding it from
//! the room actor's list.

use jid::BareJid;
use waddle_server::permissions::host_grant::RoomAffiliation;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::stanza::{
    get, is_error, is_result, pubsub_items, pubsub_publish, pubsub_retract, result_payload, set,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::room_actor::ChangeAffiliation;
use waddle_xmpp::muc::room_registry_actor::{CreateRoom, GetRoom};
use waddle_xmpp_core::event_planning::{PlanningItem, PlanningKind, NODE_EVENT_PLANNING};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::host_grant_support::{bare, OWNER, PEER, SENDER};
use super::{error_condition, join, ManagedRoom, CAROL, MUC};

/// Retrieve the workspace of `room`.
async fn read(client: &mut WsXmppClient, id: &str, room: &BareJid) -> Iq {
    round_trip(
        client,
        get(id, room.as_str(), pubsub_items(NODE_EVENT_PLANNING)),
    )
    .await
}

/// Publish `item` to the workspace of `room`.
async fn publish(client: &mut WsXmppClient, id: &str, room: &BareJid, item: &PlanningItem) -> Iq {
    round_trip(
        client,
        set(
            id,
            room.as_str(),
            pubsub_publish(NODE_EVENT_PLANNING, &item.id, item.to_element()),
        ),
    )
    .await
}

/// Retract the object `item_id` from the workspace of `room`.
async fn retract(client: &mut WsXmppClient, id: &str, room: &BareJid, item_id: &str) -> Iq {
    round_trip(
        client,
        set(
            id,
            room.as_str(),
            pubsub_retract(NODE_EVENT_PLANNING, item_id),
        ),
    )
    .await
}

/// The identifiers of the objects a workspace read returned.
fn item_ids(reply: &Iq) -> Vec<String> {
    let Some(pubsub) = result_payload(reply) else {
        return Vec::new();
    };
    pubsub
        .children()
        .filter(|child| child.name() == "items")
        .flat_map(|items| items.children())
        .filter_map(|item| item.attr("id").map(str::to_owned))
        .collect()
}

/// A shared task object with the identifier `id`.
fn task(id: &str) -> PlanningItem {
    PlanningItem::new(id, PlanningKind::Task, "Book dinner")
}

/// Give `account` an affiliation in the room actor's list of `room`, served
/// by the fixture's state, as a mirror that is out of date would hold it.
async fn mirror(
    fixture: &ManagedRoom,
    room: &BareJid,
    account: &str,
    affiliation: waddle_xmpp::Affiliation,
) {
    let actor = fixture
        .server
        .state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("room lookup")
        .expect("room actor");
    actor
        .ask(ChangeAffiliation {
            jid: bare(account),
            affiliation,
        })
        .await
        .expect("mirror affiliation");
}

/// Open the room actor of `room` on the fixture's state without a join.
async fn open_room(fixture: &ManagedRoom, room: &BareJid, channel_id: &str) {
    fixture
        .server
        .state
        .deps
        .protocol
        .room_registry
        .ask(CreateRoom {
            room_jid: room.clone(),
            waddle_id: "test".to_owned(),
            channel_id: channel_id.to_owned(),
            config: waddle_xmpp::muc::RoomConfig::default(),
        })
        .await
        .expect("room actor");
}
