use std::str::FromStr;

use jid::BareJid;
use minidom::Element;
use url::Url;

use super::DisplayNameDirectory;
use crate::config::{AccessToken, ClientResource, OAuthBearerConfig, WebSocketConfig};
use crate::discovery::{UserSearchItem, UserSearchResult};
use crate::event::ClientEvent;
use crate::mam::parse_mam_result;
use crate::messaging::{parse, MessagingEvent};
use crate::xep::xep0292::VCard4;
use crate::{ClientConfig, ConnectionConfig, XmppRuntime};

fn jid(value: &str) -> BareJid {
    value.parse().expect("test JID")
}

fn element(xml: &str) -> Element {
    xml.parse().expect("valid xml")
}

fn observe(directory: &DisplayNameDirectory, xml: &str) {
    match parse(&element(xml)).expect("message or presence") {
        MessagingEvent::Message(message) => directory.observe_message(&message),
        MessagingEvent::Presence(presence) => directory.observe_presence(&presence),
    }
}

const ALICE_IN_ROOM: &str = "<presence xmlns='jabber:client' \
    from='lobby@muc.example.com/alice' to='bob@example.com/web'>\
    <x xmlns='http://jabber.org/protocol/muc#user'>\
      <item affiliation='member' role='participant' jid='alice@example.com/phone'/>\
    </x>\
    <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick>\
    </presence>";

#[test]
fn records_the_chat_sender_by_bare_jid() {
    let directory = DisplayNameDirectory::new();
    observe(
        &directory,
        "<message xmlns='jabber:client' type='chat' from='alice@example.com/phone' \
         to='bob@example.com'><body>hi</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick></message>",
    );
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
}

#[test]
fn room_presence_records_the_real_jid_and_maps_the_occupant() {
    let directory = DisplayNameDirectory::new();
    observe(&directory, ALICE_IN_ROOM);
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
    assert_eq!(directory.display_name(&jid("lobby@muc.example.com")), None);
    assert_eq!(
        directory.occupant_real_jid(&"lobby@muc.example.com/alice".parse().expect("jid")),
        Some(jid("alice@example.com"))
    );
}

#[test]
fn groupchat_messages_are_attributed_through_the_occupant() {
    let directory = DisplayNameDirectory::new();
    observe(&directory, ALICE_IN_ROOM);
    observe(
        &directory,
        "<message xmlns='jabber:client' type='groupchat' from='lobby@muc.example.com/alice'>\
         <body>renamed</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice L.</nick></message>",
    );
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice L.")
    );
    // An occupant the room never disclosed is not attributed to anyone.
    observe(
        &directory,
        "<message xmlns='jabber:client' type='groupchat' from='lobby@muc.example.com/mallory'>\
         <body>hi</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick></message>",
    );
    assert_eq!(directory.display_name(&jid("lobby@muc.example.com")), None);
}

#[test]
fn an_occupant_message_without_a_marker_is_never_the_rooms() {
    let directory = DisplayNameDirectory::new();
    observe(&directory, ALICE_IN_ROOM);
    observe(
        &directory,
        "<message xmlns='jabber:client' type='chat' from='lobby@muc.example.com/carol'>\
         <body>psst</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Carol</nick></message>",
    );
    assert_eq!(directory.display_name(&jid("lobby@muc.example.com")), None);
}

#[test]
fn a_missing_stamp_never_erases_a_name() {
    let directory = DisplayNameDirectory::new();
    observe(&directory, ALICE_IN_ROOM);
    observe(
        &directory,
        "<presence xmlns='jabber:client' from='lobby@muc.example.com/alice'>\
         <x xmlns='http://jabber.org/protocol/muc#user'>\
           <item affiliation='member' role='participant' jid='alice@example.com/phone'/>\
         </x><show>away</show></presence>",
    );
    observe(
        &directory,
        "<message xmlns='jabber:client' type='chat' from='alice@example.com/phone'>\
         <body>no stamp</body><nick xmlns='http://jabber.org/protocol/nick'>  </nick></message>",
    );
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
}

#[test]
fn leaving_forgets_the_occupant_but_keeps_the_name() {
    let directory = DisplayNameDirectory::new();
    observe(&directory, ALICE_IN_ROOM);
    observe(
        &directory,
        "<presence xmlns='jabber:client' type='unavailable' \
         from='lobby@muc.example.com/alice'>\
         <x xmlns='http://jabber.org/protocol/muc#user'>\
           <item affiliation='member' role='none'/>\
         </x></presence>",
    );
    assert_eq!(
        directory.occupant_real_jid(&"lobby@muc.example.com/alice".parse().expect("jid")),
        None
    );
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
}

#[test]
fn archived_room_messages_use_the_archived_author() {
    let directory = DisplayNameDirectory::new();
    let result = element(
        "<message xmlns='jabber:client' from='lobby@muc.example.com' to='bob@example.com/web'>\
         <result xmlns='urn:xmpp:mam:2' queryid='q1' id='m1'>\
           <forwarded xmlns='urn:xmpp:forward:0'>\
             <delay xmlns='urn:xmpp:delay' stamp='2026-01-01T00:00:00Z'/>\
             <message xmlns='jabber:client' type='groupchat' from='lobby@muc.example.com/alice'>\
               <body>from history</body>\
               <x xmlns='http://jabber.org/protocol/muc#user'>\
                 <item jid='alice@example.com/phone'/>\
               </x>\
               <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick>\
             </message>\
           </forwarded>\
         </result></message>",
    );
    let archived = parse_mam_result(&result).expect("archived message");
    assert_eq!(
        archived
            .payload
            .message
            .as_deref()
            .and_then(|message| message.sender_display_name.as_deref()),
        Some("Alice Liddell")
    );
    // An unsolicited result, as the event bus carries it, teaches nothing.
    directory.observe_event(&ClientEvent::MamResult(Box::new(archived.clone())));
    assert_eq!(directory.display_name(&jid("alice@example.com")), None);
    // A result the query collector accepted does.
    directory.observe_archived(&archived);
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
}

#[test]
fn directory_search_results_seed_names() {
    let directory = DisplayNameDirectory::new();
    directory.observe_user_search(&UserSearchResult {
        items: vec![
            UserSearchItem {
                jid: "alice@example.com".to_string(),
                nick: Some("alice".to_string()),
                email: None,
                first: Some("Alice Liddell".to_string()),
                last: None,
            },
            UserSearchItem {
                jid: "bob@example.com".to_string(),
                nick: Some("bob".to_string()),
                email: None,
                first: Some(" ".to_string()),
                last: None,
            },
        ],
    });
    assert_eq!(
        directory.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
    assert_eq!(directory.display_name(&jid("bob@example.com")), None);
}

#[test]
fn a_vcard_full_name_seeds_the_name() {
    let directory = DisplayNameDirectory::new();
    let vcard = VCard4 {
        full_name: Some("Bob Builder".to_string()),
        ..VCard4::default()
    };
    directory.observe_vcard(&jid("bob@example.com"), &vcard);
    assert_eq!(
        directory.display_name(&jid("bob@example.com")).as_deref(),
        Some("Bob Builder")
    );
}

#[test]
fn clones_share_one_table() {
    let directory = DisplayNameDirectory::new();
    let reader = directory.clone();
    directory.record(&jid("alice@example.com"), "Alice");
    assert_eq!(
        reader.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice")
    );
}

#[test]
fn the_runtime_learns_from_routed_stanzas() {
    let config = ClientConfig::try_new(
        ConnectionConfig::new(BareJid::from_str("example.com").expect("domain")),
        WebSocketConfig::try_new(Url::parse("wss://chat.example.com/ws").expect("url"))
            .expect("transport"),
        OAuthBearerConfig::try_new(
            jid("bob@example.com"),
            ClientResource::try_new("web").expect("resource"),
            AccessToken::new("token"),
        )
        .expect("auth"),
    )
    .expect("config");
    let shared = DisplayNameDirectory::new();
    let mut runtime = XmppRuntime::try_new(config)
        .expect("runtime")
        .with_display_names(shared.clone());
    let events = runtime.handle_app_stanza(&element(ALICE_IN_ROOM));
    assert!(matches!(
        &events[0],
        ClientEvent::Messaging(MessagingEvent::Presence(presence))
            if presence.display_name.as_deref() == Some("Alice Liddell")
    ));
    let events = runtime.handle_app_stanza(&element(
        "<message xmlns='jabber:client' type='groupchat' from='lobby@muc.example.com/alice'>\
         <body>hi</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick></message>",
    ));
    assert!(matches!(
        &events[0],
        ClientEvent::Messaging(MessagingEvent::Message(message))
            if message.sender_display_name.as_deref() == Some("Alice Liddell")
    ));
    assert_eq!(
        shared.display_name(&jid("alice@example.com")).as_deref(),
        Some("Alice Liddell")
    );
    assert_eq!(
        runtime
            .display_names()
            .display_name(&jid("alice@example.com"))
            .as_deref(),
        Some("Alice Liddell")
    );
}
