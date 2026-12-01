//! XEP-0198 §5 continuity also preserves XEP-0045 room occupancy.
//!
//! A real authenticated WebSocket resume must retain the original occupancy
//! generation and deliver room messages without a MUC rejoin or departure.

#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use jid::{BareJid, FullJid};
use minidom::Element;
use std::time::Duration;
use waddle_server::sm_persistence::DatabaseSmPersistence;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{PersistedSession, SmPersistenceStorage};
use waddle_xmpp::stream_management::SM_NS;
use xmpp_parsers::message::{Id, Lang, Message, MessageType};
use xmpp_parsers::presence::{Presence, Type as PresenceType};

async fn send(client: &mut WsXmppClient, element: Element) {
    let mut bytes = Vec::new();
    element.write_to(&mut bytes).expect("serialize XML");
    client
        .send(&String::from_utf8(bytes).expect("XML UTF-8"))
        .await
        .expect("send XML");
}

async fn join(client: &mut WsXmppClient, occupant: &FullJid) -> u32 {
    let mut presence = Presence::new(PresenceType::None);
    presence.to = Some(occupant.clone().into());
    presence
        .payloads
        .push(Element::builder("x", waddle_xmpp::muc::presence::NS_MUC).build());
    send(client, presence.into()).await;
    let frames = client
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("room join completes");
    // SM counts stanzas, not stream-control elements such as <r/>.
    let handled = frames
        .iter()
        .filter(|frame| {
            let element: Element = frame.parse().expect("join response XML");
            element.ns() == xmpp_parsers::ns::JABBER_CLIENT
                && matches!(element.name(), "iq" | "message" | "presence")
        })
        .count();
    u32::try_from(handled).expect("bounded join stanza count")
}

async fn wait_for_detached(
    storage: &DatabaseSmPersistence,
    stream: &SmSessionId,
    minimum_inbound: u32,
) -> PersistedSession {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(session) = storage
                .get_session(stream)
                .await
                .expect("persisted session")
            {
                if session.inbound_count >= minimum_inbound {
                    return session;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transport loss persists the detached session")
}

async fn send_room_message(client: &mut WsXmppClient, room: &BareJid, id: &str) {
    let mut message = Message::new(Some(room.clone().into()));
    message.type_ = MessageType::Groupchat;
    message.id = Some(Id(id.to_owned()));
    message.bodies.insert(Lang::new(), id.to_owned());
    send(client, message.into()).await;
}

/// The room's reflected message is a positive barrier after resume/room
/// processing, not a timer-based assertion that happens to see no departure.
async fn observe_message_without_departure(
    observer: &mut WsXmppClient,
    occupant: &FullJid,
    message_id: &str,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame: Element = observer
                .recv()
                .await
                .expect("observer traffic")
                .parse()
                .expect("observer XML");
            if frame.is("presence", xmpp_parsers::ns::JABBER_CLIENT) {
                let presence = Presence::try_from(frame).expect("typed presence");
                assert_ne!(
                    presence.from,
                    Some(occupant.clone().into()),
                    "successful stream resumption must not announce a MUC departure or rejoin"
                );
            } else if frame.is("message", xmpp_parsers::ns::JABBER_CLIENT)
                && frame.attr("id") == Some(message_id)
            {
                assert_eq!(frame.attr("type"), Some("groupchat"));
                return;
            }
        }
    })
    .await
    .expect("room traffic reaches the observer");
}
