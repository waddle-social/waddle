//! XEP-0172: User Nickname.
//!
//! A Waddle server stamps the sender's identity-provider display name as a
//! `<nick xmlns='http://jabber.org/protocol/nick'>` child of the messages it
//! routes and archives and of the MUC presence a room broadcasts for an
//! occupant. The stamp is server-authoritative for the server's own accounts;
//! a federated sender's stanza carries its own server's (or client's) value.
//! Either way it is a display hint, never an identity: mentions and
//! "is this me" decisions use the bare JID.
//!
//! ```xml
//! <message from='room@muc.example/alice' type='groupchat'>
//!   <body>Hello!</body>
//!   <nick xmlns='http://jabber.org/protocol/nick'>Alice Liddell</nick>
//! </message>
//! ```

use minidom::Element;

use crate::pep::NS_PUBSUB;

/// Namespace for XEP-0172 User Nickname.
pub const NS_NICK: &str = "http://jabber.org/protocol/nick";

/// PEP node a user publishes their nickname to (XEP-0172 §3, XEP-0163).
pub const PEP_NODE_NICK: &str = NS_NICK;

const NS_CLIENT: &str = "jabber:client";

/// The trimmed `<nick/>` text carried directly on `stanza`, or `None` when
/// the stanza has no nick child or only a blank one.
#[must_use]
pub fn parse_nick(stanza: &Element) -> Option<String> {
    stanza
        .get_child("nick", NS_NICK)
        .map(Element::text)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

/// Build a `get` IQ requesting the latest item of `target_jid`'s nickname
/// PEP node (XEP-0172 §3 via XEP-0163 / XEP-0060 `<items/>`).
#[must_use]
pub fn build_fetch_nick_iq(target_jid: &str, request_id: &str) -> Element {
    Element::builder("iq", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "get")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), target_jid)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), request_id)
        .append(
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("items", NS_PUBSUB)
                        .attr(minidom::rxml::xml_ncname!("node").to_owned(), PEP_NODE_NICK)
                        .build(),
                )
                .build(),
        )
        .build()
}

/// The trimmed nickname in a successful XEP-0060 items result for the
/// nickname node, or `None` when the node has no item or a blank nick.
#[must_use]
pub fn parse_pep_nick(iq: &Element) -> Option<String> {
    let item = iq
        .get_child("pubsub", NS_PUBSUB)?
        .get_child("items", NS_PUBSUB)
        .filter(|items| items.attr("node") == Some(PEP_NODE_NICK))?
        .get_child("item", NS_PUBSUB)?;
    parse_nick(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_iq_asks_for_the_nick_node_items() {
        let iq = build_fetch_nick_iq("rawkode@rawkode.chat", "n1");
        assert_eq!(iq.attr("type"), Some("get"));
        assert_eq!(iq.attr("to"), Some("rawkode@rawkode.chat"));
        let items = iq
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
            .expect("items");
        assert_eq!(items.attr("node"), Some(PEP_NODE_NICK));
    }

    #[test]
    fn parses_the_nick_of_a_pep_items_result() {
        let iq = element(
            "<iq xmlns='jabber:client' type='result'>\
             <pubsub xmlns='http://jabber.org/protocol/pubsub'>\
             <items node='http://jabber.org/protocol/nick'>\
             <item id='current'><nick xmlns='http://jabber.org/protocol/nick'> David </nick></item>\
             </items></pubsub></iq>",
        );
        assert_eq!(parse_pep_nick(&iq).as_deref(), Some("David"));
        let other_node = element(
            "<iq xmlns='jabber:client' type='result'>\
             <pubsub xmlns='http://jabber.org/protocol/pubsub'>\
             <items node='urn:other'>\
             <item id='current'><nick xmlns='http://jabber.org/protocol/nick'>David</nick></item>\
             </items></pubsub></iq>",
        );
        assert_eq!(parse_pep_nick(&other_node), None);
    }

    fn element(xml: &str) -> Element {
        xml.parse().expect("valid xml")
    }

    #[test]
    fn parses_a_trimmed_nick() {
        let stanza = element(
            "<message xmlns='jabber:client'>\
             <nick xmlns='http://jabber.org/protocol/nick'>  Alice Liddell </nick>\
             </message>",
        );
        assert_eq!(parse_nick(&stanza).as_deref(), Some("Alice Liddell"));
    }

    #[test]
    fn blank_or_foreign_nicks_are_absent() {
        let blank = element(
            "<message xmlns='jabber:client'>\
             <nick xmlns='http://jabber.org/protocol/nick'>   </nick>\
             </message>",
        );
        assert_eq!(parse_nick(&blank), None);
        let foreign = element(
            "<message xmlns='jabber:client'><nick xmlns='urn:example'>Alice</nick></message>",
        );
        assert_eq!(parse_nick(&foreign), None);
    }
}
