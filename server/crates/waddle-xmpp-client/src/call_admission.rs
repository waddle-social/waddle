//! The waiting room of a room call, as somebody held by it uses it
//! (`server/docs/specs/call-admission.md`).

use jid::BareJid;
use minidom::rxml::xml_ncname;
use minidom::Element;
pub use waddle_xmpp_core::waddle_call_admission::KnockStatus;
use waddle_xmpp_core::waddle_call_admission::{Request, NS_CALL_ADMISSION};

use crate::messaging::NS_CLIENT;

/// What to ask a room about our knock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnockRequest {
    /// Ask to be let in. While already waiting, moves the wait to this device.
    Knock,
    /// Read where the knock stands, without knocking.
    Read,
    /// Stop waiting, on every device of the account.
    Withdraw,
}

impl KnockRequest {
    /// The IQ that puts this request to `room`.
    #[must_use]
    pub fn to_iq(self, room: &BareJid) -> Element {
        let (iq_type, payload) = match self {
            Self::Knock => ("set", Request::Knock),
            Self::Read => ("get", Request::Knock),
            Self::Withdraw => ("set", Request::Withdraw),
        };
        Element::builder("iq", NS_CLIENT)
            .attr(xml_ncname!("type").to_owned(), iq_type)
            .attr(
                xml_ncname!("id").to_owned(),
                uuid::Uuid::new_v4().to_string(),
            )
            .attr(xml_ncname!("to").to_owned(), room.as_str())
            .append(Element::from(payload))
            .build()
    }
}

/// Where the knock stands, from the room's answer. `None` when it cannot be
/// read. The caller checks who sent it
/// ([`is_reply_from`](crate::xep::xep0215::is_reply_from)).
#[must_use]
pub fn parse_knock_status(reply: &Element) -> Option<KnockStatus> {
    KnockStatus::try_from(reply.get_child("knock", NS_CALL_ADMISSION)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room() -> BareJid {
        "team@muc.example.org".parse().expect("room")
    }

    fn reply(knock: &str) -> Element {
        format!("<iq xmlns='jabber:client' type='result' from='team@muc.example.org' id='k1'>{knock}</iq>")
            .parse()
            .expect("reply")
    }

    #[test]
    fn each_request_has_the_wire_shape_of_the_spec() {
        for (request, iq_type, payload) in [
            (KnockRequest::Knock, "set", "knock"),
            (KnockRequest::Read, "get", "knock"),
            (KnockRequest::Withdraw, "set", "withdraw"),
        ] {
            let iq = request.to_iq(&room());
            assert_eq!(iq.attr("type"), Some(iq_type));
            assert_eq!(iq.attr("to"), Some("team@muc.example.org"));
            assert!(iq.attr("id").is_some_and(|id| !id.is_empty()));
            let expected: Element = format!("<{payload} xmlns='urn:waddle:call-admission:0'/>")
                .parse()
                .expect("payload");
            assert_eq!(iq.children().collect::<Vec<_>>(), [&expected]);
        }
    }

    #[test]
    fn the_rooms_answer_says_where_the_knock_stands() {
        let waiting = reply(
            "<knock xmlns='urn:waddle:call-admission:0' status='waiting' expires='2026-12-24T18:05:00Z'/>",
        );
        let Some(KnockStatus::Waiting { expires }) = parse_knock_status(&waiting) else {
            panic!("waiting");
        };
        assert_eq!(expires.to_rfc3339(), "2026-12-24T18:05:00+00:00");
        assert_eq!(
            parse_knock_status(&reply(
                "<knock xmlns='urn:waddle:call-admission:0' status='admitted'/>"
            )),
            Some(KnockStatus::Admitted)
        );
        assert_eq!(parse_knock_status(&reply("")), None);
    }
}
