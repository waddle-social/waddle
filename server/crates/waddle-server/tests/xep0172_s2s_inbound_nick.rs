//! XEP-0172 across S2S, inbound: a room of this deployment stamps the
//! display names of its own accounts only. A remote occupant's nickname is
//! its own server's to vouch for, so the room relays it as it arrived, on
//! the occupant's messages and its in-room presence alike.
//!
//! The deployments are those of `s2s_inbound_muc_support`: `example.com`
//! runs the production room host over a WebSocket state with an in-memory
//! SQLite database, and `home-b.test` is a connection manager that keeps
//! what it receives.
#![cfg(feature = "test-support")]

// The fixture serves several suites; each uses a part of it.
#[allow(dead_code, unused_imports)]
mod s2s_inbound_muc_support;

use minidom::Element;
use s2s_inbound_muc_support::{
    local_receives, remote_payload, room_with_remote_occupant, ARRIVES, BOB, BOB_OCCUPANT, ROOM,
};
use waddle_server::s2s::route::RouterLimits;
use waddle_xmpp::xep::NS_NICK;
use xmpp_parsers::presence::{Presence, Show, Type as PresenceType};

const REMOTE_NICK: &str = "Bob from Home B";

fn no_change(_: &mut s2s_inbound_muc_support::Spec) {}

fn nick_element() -> Element {
    Element::builder("nick", NS_NICK)
        .append(REMOTE_NICK)
        .build()
}

fn nicks(stanza: &Element) -> Vec<String> {
    stanza
        .children()
        .filter(|child| child.is("nick", NS_NICK))
        .map(Element::text)
        .collect()
}

#[tokio::test]
async fn a_remote_occupants_own_nick_reaches_local_occupants_untouched() {
    let (hosted, mut alice, _own) =
        room_with_remote_occupant(RouterLimits::default(), no_change).await;

    let mut message = remote_payload(BOB, ROOM, "remote-nick-1", nick_element());
    message.bodies.insert(
        xmpp_parsers::message::Lang(String::new()),
        "hello from home-b".to_owned(),
    );
    hosted.peer_sends(message).await;
    let relayed = local_receives(&mut alice, ARRIVES, |stanza| {
        stanza.name() == "message"
            && stanza.attr("from") == Some(BOB_OCCUPANT)
            && stanza.children().any(|child| child.name() == "body")
    })
    .await
    .expect("the remote occupant's message reaches the local occupant");
    assert_eq!(nicks(&relayed), [REMOTE_NICK], "{relayed:?}");

    let mut update = Presence::new(PresenceType::None);
    update.from = Some(BOB.parse().expect("remote occupant"));
    update.to = Some(BOB_OCCUPANT.parse().expect("occupant JID"));
    update.show = Some(Show::Away);
    update.payloads.push(nick_element());
    hosted.peer_sends(update).await;
    let reflected = local_receives(&mut alice, ARRIVES, |stanza| {
        stanza.name() == "presence"
            && stanza.attr("from") == Some(BOB_OCCUPANT)
            && stanza.children().any(|child| child.name() == "show")
    })
    .await
    .expect("the remote occupant's presence update reaches the local occupant");
    assert_eq!(nicks(&reflected), [REMOTE_NICK], "{reflected:?}");
}
