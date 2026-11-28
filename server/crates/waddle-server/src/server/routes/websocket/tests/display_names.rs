//! XEP-0172: the server stamps a local account's identity-provider display
//! name on the messages it carries and the room presence it builds for the
//! account, replacing whatever nickname the client sent.

use super::{
    create_test_server_owner_session, create_test_session, create_test_websocket_state,
    handle_message_for_test, handle_muc_join_with_occupancy_session, mpsc, parse_message_for_test,
    record_test_occupancy_session, register_test_connection, stanza_to_xml, BareJid, Element,
    FromStr, FullJid, Session, WebSocketState,
};
use crate::db::actor::DbExecute;
use crate::db::Value;
use crate::server::routes::websocket::handlers::presence::{
    try_handle_muc_presence_update, PresenceNickAuthority,
};
use tokio::sync::mpsc::Receiver;
use waddle_xmpp::mam::MamArchiveKind;
use waddle_xmpp::registry::OutboundStanza;
use waddle_xmpp::xep::NS_NICK;

const ALICE_NAME: &str = "Alice Liddell";
const BOB_NAME: &str = "Bob the Builder";

async fn set_display_name(state: &WebSocketState, localpart: &str, name: Option<&str>) {
    state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .ask(DbExecute {
            sql: "UPDATE users SET display_name = ? WHERE jid = ?".to_string(),
            params: vec![
                name.map_or(Value::NullText, Value::from),
                format!("{localpart}@example.com").into(),
            ],
        })
        .await
        .expect("update display name");
}

/// Every `<nick/>` child of a top-level stanza, in order.
fn nicks(xml: &str) -> Vec<String> {
    Element::from_str(xml)
        .unwrap_or_else(|error| panic!("stanza XML ({error}): {xml}"))
        .children()
        .filter(|child| child.is("nick", NS_NICK))
        .map(Element::text)
        .collect()
}

fn drain(rx: &mut Receiver<OutboundStanza>) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|outbound| stanza_to_xml(&outbound.stanza))
        .collect()
}

fn frame_containing<'a>(frames: &'a [String], needle: &str) -> &'a str {
    frames
        .iter()
        .find(|frame| frame.contains(needle))
        .unwrap_or_else(|| panic!("no frame contains {needle:?}: {frames:?}"))
}

async fn join(
    state: &WebSocketState,
    room: &BareJid,
    jid: &FullJid,
    nick: &str,
    session: Option<&Session>,
) -> Vec<String> {
    handle_muc_join_with_occupancy_session(
        state,
        "example.com",
        room,
        jid,
        nick,
        None,
        (record_test_occupancy_session(state, jid), session),
    )
    .await
}

async fn archived_stanzas(
    state: &WebSocketState,
    archive: &BareJid,
    kind: MamArchiveKind,
) -> Vec<String> {
    state
        .deps
        .protocol
        .mam_storage
        .query_messages(archive, kind, &Default::default())
        .await
        .expect("query archive")
        .messages
        .into_iter()
        .filter_map(|row| row.stanza_xml)
        .collect()
}

fn chat(to: &str, body: &str, client_nick: Option<&str>) -> xmpp_parsers::message::Message {
    let nick = client_nick
        .map(|nick| format!("<nick xmlns='{NS_NICK}'>{nick}</nick>"))
        .unwrap_or_default();
    parse_message_for_test(&format!(
        "<message xmlns='jabber:client' to='{to}' type='chat' id='{body}'>\
            <body>{body}</body>{nick}\
         </message>"
    ))
}

#[tokio::test]
async fn direct_message_carries_the_senders_display_name_over_a_client_nick() {
    let state = create_test_websocket_state().await;
    let alice_session = create_test_session(state.as_ref(), "alice").await;
    create_test_session(state.as_ref(), "bob").await;
    set_display_name(state.as_ref(), "alice", Some(ALICE_NAME)).await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/phone".parse().expect("bob");
    let (bob_tx, mut bob_rx) = mpsc::channel(16);
    register_test_connection(state.as_ref(), &bob, bob_tx).await;

    handle_message_for_test(
        state.as_ref(),
        &alice,
        Some(&alice_session),
        chat("bob@example.com", "stamped-dm", Some("Mallory")),
    )
    .await;

    let delivered = drain(&mut bob_rx);
    let message = frame_containing(&delivered, "stamped-dm");
    assert_eq!(nicks(message), [ALICE_NAME], "{message}");

    // Both personal archives replay the stamped stanza (MAM results are
    // built from the stored stanza XML).
    for owner in ["alice@example.com", "bob@example.com"] {
        let archive: BareJid = owner.parse().expect("archive");
        let rows = archived_stanzas(state.as_ref(), &archive, MamArchiveKind::Personal).await;
        let row = frame_containing(&rows, "stamped-dm");
        assert_eq!(nicks(row), [ALICE_NAME], "{owner} archive: {row}");
    }
}

#[tokio::test]
async fn direct_message_from_an_account_without_a_display_name_carries_no_nick() {
    let state = create_test_websocket_state().await;
    let alice_session = create_test_session(state.as_ref(), "alice").await;
    create_test_session(state.as_ref(), "bob").await;
    set_display_name(state.as_ref(), "alice", None).await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/phone".parse().expect("bob");
    let (bob_tx, mut bob_rx) = mpsc::channel(16);
    register_test_connection(state.as_ref(), &bob, bob_tx).await;

    handle_message_for_test(
        state.as_ref(),
        &alice,
        Some(&alice_session),
        chat("bob@example.com", "unnamed-dm", Some("Mallory")),
    )
    .await;

    let delivered = drain(&mut bob_rx);
    let message = frame_containing(&delivered, "unnamed-dm");
    assert!(
        nicks(message).is_empty(),
        "a client nick never stands in for a missing display name: {message}"
    );
}

#[tokio::test]
async fn room_traffic_names_local_occupants_by_display_name() {
    let state = create_test_websocket_state().await;
    let alice_session = create_test_server_owner_session(state.as_ref(), "alice").await;
    let bob_session = create_test_session(state.as_ref(), "bob").await;
    set_display_name(state.as_ref(), "alice", Some(ALICE_NAME)).await;
    set_display_name(state.as_ref(), "bob", Some(BOB_NAME)).await;
    let room: BareJid = "names@muc.example.com".parse().expect("room");
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/phone".parse().expect("bob");
    let (alice_tx, mut alice_rx) = mpsc::channel(64);
    let (bob_tx, mut bob_rx) = mpsc::channel(64);
    register_test_connection(state.as_ref(), &alice, alice_tx).await;
    register_test_connection(state.as_ref(), &bob, bob_tx).await;

    let alice_join = join(state.as_ref(), &room, &alice, "alice", Some(&alice_session)).await;
    let alice_self = frame_containing(&alice_join, &format!("from='{room}/alice'"));
    assert_eq!(
        nicks(alice_self),
        [ALICE_NAME],
        "self-presence: {alice_self}"
    );
    drain(&mut alice_rx);

    // The joiner's replay of the occupants already present, its own
    // self-presence, and the occupants' notice of its arrival.
    let bob_join = join(state.as_ref(), &room, &bob, "bob", Some(&bob_session)).await;
    let replay = frame_containing(&bob_join, &format!("from='{room}/alice'"));
    assert_eq!(nicks(replay), [ALICE_NAME], "join replay: {replay}");
    let bob_self = frame_containing(&bob_join, &format!("from='{room}/bob'"));
    assert_eq!(nicks(bob_self), [BOB_NAME], "self-presence: {bob_self}");
    let arrivals = drain(&mut alice_rx);
    let arrival = frame_containing(&arrivals, &format!("from='{room}/bob'"));
    assert_eq!(nicks(arrival), [BOB_NAME], "arrival broadcast: {arrival}");

    // A groupchat message: the reflection to occupants and the room archive.
    let message = parse_message_for_test(&format!(
        "<message xmlns='jabber:client' to='{room}' type='groupchat' id='room-stamp'>\
            <body>room-stamp</body><nick xmlns='{NS_NICK}'>Mallory</nick>\
         </message>"
    ));
    let replies =
        handle_message_for_test(state.as_ref(), &alice, Some(&alice_session), message).await;
    let reflected: Vec<String> = drain(&mut bob_rx).into_iter().chain(replies).collect();
    let reflection = frame_containing(&reflected, "room-stamp");
    assert_eq!(nicks(reflection), [ALICE_NAME], "reflection: {reflection}");
    let rows = archived_stanzas(state.as_ref(), &room, MamArchiveKind::Room).await;
    let row = frame_containing(&rows, "room-stamp");
    assert_eq!(nicks(row), [ALICE_NAME], "room archive: {row}");

    // A private message through the room.
    drain(&mut bob_rx);
    let private = parse_message_for_test(&format!(
        "<message xmlns='jabber:client' to='{room}/bob' type='chat' id='pm-stamp'>\
            <body>pm-stamp</body><nick xmlns='{NS_NICK}'>Mallory</nick>\
            <x xmlns='http://jabber.org/protocol/muc#user'/>\
         </message>"
    ));
    handle_message_for_test(state.as_ref(), &alice, Some(&alice_session), private).await;
    let delivered = drain(&mut bob_rx);
    let pm = frame_containing(&delivered, "pm-stamp");
    assert_eq!(nicks(pm), [ALICE_NAME], "private message: {pm}");
}

#[tokio::test]
async fn reflected_presence_update_stamps_local_accounts_and_keeps_remote_nicks() {
    let state = create_test_websocket_state().await;
    let alice_session = create_test_server_owner_session(state.as_ref(), "alice").await;
    set_display_name(state.as_ref(), "alice", Some(ALICE_NAME)).await;
    let room: BareJid = "updates@muc.example.com".parse().expect("room");
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let (alice_tx, _alice_rx) = mpsc::channel(64);
    register_test_connection(state.as_ref(), &alice, alice_tx).await;
    join(state.as_ref(), &room, &alice, "alice", Some(&alice_session)).await;
    let session = super::current_test_occupancy_session(state.as_ref(), &alice);
    let update = xmpp_parsers::presence::Presence::try_from(
        Element::from_str(&format!(
            "<presence xmlns='jabber:client' from='{alice}' to='{room}/alice'>\
                <show>away</show><nick xmlns='{NS_NICK}'>Client Nick</nick>\
             </presence>"
        ))
        .expect("presence XML"),
    )
    .expect("presence");

    for (authority, expected) in [
        (PresenceNickAuthority::LocalAccount, ALICE_NAME),
        (PresenceNickAuthority::Remote, "Client Nick"),
    ] {
        let replies = try_handle_muc_presence_update(
            state.as_ref(),
            &room,
            &alice,
            "alice",
            session,
            &update,
            authority,
        )
        .await
        .expect("an occupant's presence is an update");
        let reflected = frame_containing(&replies, "<show>away</show>");
        assert_eq!(nicks(reflected), [expected], "{authority:?}: {reflected}");
    }
}
