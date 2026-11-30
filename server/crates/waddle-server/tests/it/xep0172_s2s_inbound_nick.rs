//! XEP-0172 across S2S, inbound: how a room of this deployment names the
//! occupants of other servers.
//!
//! A remote occupant has no account here. Its server announces the name
//! the occupant goes by in a `<nick/>` on its join and presence updates;
//! the room takes that name only from the S2S stream that authenticated the
//! occupant's own domain, normalises it like a client's input (trimmed,
//! capped, a blank one ignored), and stamps it on every presence it sends
//! for the occupant: the join reflection, the replay to a later joiner and
//! each update. A client learns the occupant's name from that presence,
//! which also discloses its real address. Everything else a remote
//! occupant's server sent is rebuilt from the ADR-0020 allowlist before the
//! room sees it, and a `<nick/>` on a message is not on it: messages
//! carry no nickname.
//!
//! The deployments are those of `s2s_inbound_muc_support`: `example.com`
//! runs the production room host over a WebSocket state with an in-memory
//! SQLite database, and `home-b.test` is a connection manager that keeps
//! what it receives.
#![cfg(feature = "test-support")]

// The fixture serves several suites; each uses a part of it.
#[allow(dead_code, unused_imports)]
#[path = "s2s_inbound_muc_support/mod.rs"]
mod s2s_inbound_muc_support;

use minidom::Element;
use s2s_inbound_muc_support::{
    local_receives, presence_between, remote_join, remote_payload, room_with_remote_occupant,
    Hosted, ARRIVES, BOB, BOB_OCCUPANT, ROOM,
};
use waddle_server::s2s::conn::StreamDirection;
use waddle_server::s2s::route::{PrincipalError, RemotePrincipal, RouterLimits};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::xep::NS_NICK;
use xmpp_parsers::presence::{Presence, Show, Type as PresenceType};

const NAME: &str = "Bob from Home B";

fn no_change(_: &mut s2s_inbound_muc_support::Spec) {}

fn nick_element(name: &str) -> Element {
    Element::builder("nick", NS_NICK).append(name).build()
}

fn nicks(stanza: &Element) -> Vec<String> {
    stanza
        .children()
        .filter(|child| child.is("nick", NS_NICK))
        .map(Element::text)
        .collect()
}

/// `alice@example.com/desk` in the room, which she created, and Bob's join
/// from `home-b.test` carrying `announced` (none when `None`): the
/// deployment, alice's client and the room's own presence for Bob as
/// `home-b.test` received it.
async fn room_joined_by_bob(announced: Option<&str>) -> (Hosted, WsXmppClient, Element) {
    let hosted = Hosted::start(RouterLimits::default(), no_change).await;
    let mut alice = hosted.room_creator("alice", "desk").await;
    s2s_inbound_muc_support::local_join(&mut alice, ROOM, "alice").await;
    let mut join = remote_join(BOB, ROOM, "bob", "join-1");
    if let Some(announced) = announced {
        join.payloads.push(nick_element(announced));
    }
    hosted.peer_sends(join).await;
    let own = hosted
        .at_peer(|stanza| {
            presence_between(stanza, BOB_OCCUPANT, BOB)
                && s2s_inbound_muc_support::statuses(stanza).contains(&"110".to_owned())
        })
        .await
        .expect("the room's own presence for the remote occupant");
    (hosted, alice, own)
}

fn bob_presence(alice_saw: &Element) -> bool {
    alice_saw.name() == "presence" && alice_saw.attr("from") == Some(BOB_OCCUPANT)
}

#[tokio::test]
async fn a_remote_occupants_message_carries_no_nick_and_an_update_without_one_stamps_none() {
    let (hosted, mut alice, _own) =
        room_with_remote_occupant(RouterLimits::default(), no_change).await;

    let mut message = remote_payload(BOB, ROOM, "remote-nick-1", nick_element(NAME));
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
    assert!(nicks(&relayed).is_empty(), "{relayed:?}");

    // An update that announces no name stamps none.
    let mut update = Presence::new(PresenceType::None);
    update.from = Some(BOB.parse().expect("remote occupant"));
    update.to = Some(BOB_OCCUPANT.parse().expect("occupant JID"));
    update.show = Some(Show::Away);
    hosted.peer_sends(update).await;
    let reflected = local_receives(&mut alice, ARRIVES, |stanza| {
        bob_presence(stanza) && stanza.children().any(|child| child.name() == "show")
    })
    .await
    .expect("the remote occupant's presence update reaches the local occupant");
    assert!(nicks(&reflected).is_empty(), "{reflected:?}");
}

#[tokio::test]
async fn a_remote_occupants_join_is_reflected_with_the_name_its_server_announced() {
    let (hosted, mut alice, own) = room_joined_by_bob(Some(&format!("  {NAME}  "))).await;
    // The room's own presence for the occupant, as its server receives it.
    assert_eq!(nicks(&own), [NAME], "{own:?}");

    // And the presence the room's local occupants get, which discloses the
    // occupant's real address beside the name.
    let announced = local_receives(&mut alice, ARRIVES, bob_presence)
        .await
        .expect("the join reaches the local occupant");
    assert_eq!(nicks(&announced), [NAME], "{announced:?}");
    drop(hosted);
}

#[tokio::test]
async fn a_remote_occupant_is_replayed_to_a_later_joiner_with_its_name() {
    let (hosted, _alice, _own) = room_joined_by_bob(Some(NAME)).await;
    let mut carol = hosted.client("carol", "laptop").await;
    let join = Element::builder("presence", "jabber:client")
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{ROOM}/carol"),
        )
        .append(Element::builder("x", s2s_inbound_muc_support::NS_MUC).build())
        .build();
    carol.send(&String::from(&join)).await.expect("send join");
    let replayed = local_receives(&mut carol, ARRIVES, bob_presence)
        .await
        .expect("the room replays the remote occupant to the later joiner");
    assert_eq!(nicks(&replayed), [NAME], "{replayed:?}");
}

#[tokio::test]
async fn a_presence_update_refreshes_the_name_and_a_blank_one_keeps_it() {
    let (hosted, mut alice, _own) = room_joined_by_bob(Some(NAME)).await;
    local_receives(&mut alice, ARRIVES, bob_presence)
        .await
        .expect("the join reaches the local occupant");

    let update = |announced: &str, show: Show| {
        let mut update = Presence::new(PresenceType::None);
        update.from = Some(BOB.parse().expect("remote occupant"));
        update.to = Some(BOB_OCCUPANT.parse().expect("occupant JID"));
        update.show = Some(show);
        update.payloads.push(nick_element(announced));
        update
    };

    hosted.peer_sends(update("Robert", Show::Away)).await;
    let renamed = local_receives(&mut alice, ARRIVES, |stanza| {
        bob_presence(stanza) && stanza.children().any(|child| child.name() == "show")
    })
    .await
    .expect("the update reaches the local occupant");
    assert_eq!(nicks(&renamed), ["Robert"], "{renamed:?}");

    // A blank announcement is ignored: the last name stands.
    hosted.peer_sends(update("   ", Show::Dnd)).await;
    let kept = local_receives(&mut alice, ARRIVES, |stanza| {
        bob_presence(stanza)
            && stanza
                .children()
                .any(|child| child.name() == "show" && child.text() == "dnd")
    })
    .await
    .expect("the second update reaches the local occupant");
    assert_eq!(nicks(&kept), ["Robert"], "{kept:?}");
}

#[tokio::test]
async fn a_blank_announcement_names_no_one() {
    let (_hosted, mut alice, own) = room_joined_by_bob(Some("   ")).await;
    assert!(nicks(&own).is_empty(), "{own:?}");
    let announced = local_receives(&mut alice, ARRIVES, bob_presence)
        .await
        .expect("the join reaches the local occupant");
    assert!(nicks(&announced).is_empty(), "{announced:?}");
}

#[tokio::test]
async fn an_over_long_name_is_capped() {
    let long = "x".repeat(1_000);
    let (_hosted, _alice, own) = room_joined_by_bob(Some(&long)).await;
    let named = nicks(&own);
    assert_eq!(named.len(), 1, "{own:?}");
    assert_eq!(named[0].chars().count(), 128, "{own:?}");
}

#[tokio::test]
async fn a_name_is_taken_only_from_the_stream_of_the_accounts_own_domain() {
    let (hosted, _alice, _own) = room_joined_by_bob(None).await;
    let inbound = hosted
        .service
        .handle
        .streams()
        .into_iter()
        .find(|stream| stream.direction() == StreamDirection::Inbound)
        .expect("example.com holds the inbound stream from home-b.test");
    let names = &hosted.state.deps.app_state.account_display_names;
    let bare = |raw: &str| raw.parse::<jid::BareJid>().expect("bare JID");

    // A principal exists only for an address at the domain the stream
    // authenticated, and a name is recorded for a principal alone: no
    // stream can name an account of another domain.
    for address in ["mallory@other.test/phone", "bob@sub.home-b.test/phone"] {
        assert_eq!(
            RemotePrincipal::from_stream(&inbound, &address.parse().expect("address")),
            Err(PrincipalError::WrongDomain),
            "{address}"
        );
    }
    let principal = RemotePrincipal::from_stream(&inbound, &BOB.parse().expect("address"))
        .expect("a principal of the stream");

    // Blank names are ignored and a name is normalised.
    assert!(!names.record_remote(&principal, "   "));
    assert_eq!(names.remote_name(&bare("bob@home-b.test")), None);
    assert!(names.record_remote(&principal, &format!("  {NAME}  ")));
    assert_eq!(
        names.remote_name(&bare("bob@home-b.test")).as_deref(),
        Some(NAME)
    );
    assert_eq!(names.remote_name(&bare("mallory@other.test")), None);
    assert_eq!(names.remote_name(&bare("alice@example.com")), None);
}
