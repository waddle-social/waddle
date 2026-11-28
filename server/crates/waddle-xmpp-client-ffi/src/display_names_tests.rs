use jid::BareJid;
use minidom::Element;
use waddle_xmpp_client::mam::parse_mam_result;
use waddle_xmpp_client::messaging::{self, MessagingEvent};

use crate::convert::{archived_to_ffi, inbound_to_ffi, presence_to_ffi};
use crate::test_support::offline_client;
use crate::{WaddleMentionDirectory, WaddleMentionTarget, WaddleSendOptions};

fn element(xml: &str) -> Element {
    xml.parse().expect("fixture parses")
}

fn alice() -> BareJid {
    "alice@waddle.test".parse().expect("bare JID")
}

#[test]
fn live_messages_carry_the_sender_display_name() {
    let stanza = element(
        "<message xmlns='jabber:client' type='groupchat' from='lobby@muc.waddle.test/alice'>\
         <body>hi</body>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick></message>",
    );
    let Some(MessagingEvent::Message(message)) = messaging::parse(&stanza) else {
        panic!("expected a message");
    };
    assert_eq!(
        inbound_to_ffi(*message).sender_display_name.as_deref(),
        Some("Alice Liddell")
    );
}

#[test]
fn archived_messages_carry_the_sender_display_name() {
    let stanza = element(
        "<message xmlns='jabber:client' from='alice@waddle.test'>\
         <result xmlns='urn:xmpp:mam:2' queryid='q1' id='m1'>\
           <forwarded xmlns='urn:xmpp:forward:0'>\
             <delay xmlns='urn:xmpp:delay' stamp='2026-01-01T00:00:00Z'/>\
             <message xmlns='jabber:client' type='chat' from='bob@waddle.test/phone' \
                      to='alice@waddle.test'>\
               <body>from history</body>\
               <nick xmlns='http://jabber.org/protocol/nick'>Bob Builder</nick>\
             </message>\
           </forwarded>\
         </result></message>",
    );
    let archived = parse_mam_result(&stanza).expect("MAM result");
    let archived = archived_to_ffi(archived).expect("archived message");
    assert_eq!(archived.sender_display_name.as_deref(), Some("Bob Builder"));
}

#[test]
fn occupant_presence_carries_the_display_name() {
    let stanza = element(
        "<presence xmlns='jabber:client' from='lobby@muc.waddle.test/alice'>\
         <x xmlns='http://jabber.org/protocol/muc#user'>\
           <item affiliation='member' role='participant' jid='alice@waddle.test/phone'/>\
         </x>\
         <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick></presence>",
    );
    let Some(MessagingEvent::Presence(presence)) = messaging::parse(&stanza) else {
        panic!("expected a presence");
    };
    let presence = presence_to_ffi(*presence);
    assert_eq!(presence.display_name.as_deref(), Some("Alice Liddell"));
    assert_eq!(presence.muc_jid.as_deref(), Some("alice@waddle.test/phone"));
}

#[test]
fn the_client_looks_up_learned_display_names() {
    let client = offline_client();
    assert_eq!(client.display_name("alice@waddle.test".to_string()), None);
    client.display_names().record(&alice(), "Alice Liddell");
    assert_eq!(
        client
            .display_name("alice@waddle.test".to_string())
            .as_deref(),
        Some("Alice Liddell")
    );
    assert_eq!(client.display_name("not a jid@".to_string()), None);
}

#[test]
fn send_options_resolve_typed_display_names_from_the_client() {
    let client = offline_client();
    client.display_names().record(&alice(), "Alice Liddell");
    let options = client
        .resolve_send_options(WaddleSendOptions {
            mention_directory: Some(WaddleMentionDirectory {
                targets: vec![WaddleMentionTarget {
                    label: "alice".to_string(),
                    jid: "alice@waddle.test".to_string(),
                    display_name: None,
                }],
                broadcasts: false,
            }),
            ..Default::default()
        })
        .expect("options convert");
    let directory = options.mention_directory.expect("mention directory");
    assert_eq!(
        directory.targets[0].display_name.as_deref(),
        Some("Alice Liddell")
    );
}
