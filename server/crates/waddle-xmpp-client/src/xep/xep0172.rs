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

/// Namespace for XEP-0172 User Nickname.
pub const NS_NICK: &str = "http://jabber.org/protocol/nick";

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

#[cfg(test)]
mod tests {
    use super::*;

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
