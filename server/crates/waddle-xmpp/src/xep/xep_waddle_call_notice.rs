//! Waddle participant notices are ordinary room messages with a readable
//! body and a structured code and values for localized client rendering.

use jid::{BareJid, FullJid, Jid};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

use super::xep0334::{add_hint, Hint};

pub use waddle_xmpp_core::waddle_call_notice::{
    InvalidNoticeIdentifier, NoticeCode, NoticePayload, NoticeValue, NoticeValueName,
    NoticeValueText, NS_WADDLE_CALL_NOTICE,
};

/// Room-wide templates are addressed separately to each occupant by the
/// room broadcaster. Personal notices name exactly one connected resource.
#[derive(Debug, Clone, Copy)]
pub enum NoticeDelivery<'a> {
    RoomWide,
    Personal(&'a FullJid),
}

/// Build a room-authored message. The caller supplies the actual language
/// of the readable body, including when the tenant default is unsupported.
pub fn build_notice_message(
    room: &BareJid,
    delivery: NoticeDelivery<'_>,
    language: Lang,
    body: String,
    payload: &NoticePayload,
) -> Message {
    let (message_type, to) = match delivery {
        NoticeDelivery::RoomWide => (MessageType::Groupchat, None),
        // XEP-0045 uses normal messages from the room's bare JID for
        // service notices. A personal notice is not occupant private chat.
        NoticeDelivery::Personal(recipient) => {
            (MessageType::Normal, Some(Jid::from(recipient.clone())))
        }
    };
    let mut message = Message::new_with_type(message_type, to);
    message.from = Some(Jid::from(room.clone()));
    message.id = Some(Id(uuid::Uuid::new_v4().to_string()));
    message.bodies.insert(language, body);
    message.payloads.push(payload.to_element());
    add_hint(&mut message, Hint::NoStore);
    // XEP-0334 forbids no-copy on a message not addressed to a full JID.
    if matches!(delivery, NoticeDelivery::Personal(_)) {
        add_hint(&mut message, Hint::NoCopy);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::room::archive::is_archivable;
    use crate::xep::xep0334::has_hint;
    use minidom::Element;

    fn payload() -> NoticePayload {
        NoticePayload {
            code: NoticeCode::new("test-event").expect("valid code"),
            values: vec![NoticeValue {
                name: NoticeValueName::new("actor").expect("valid name"),
                value: NoticeValueText::new("Ana & Bea <3"),
            }],
        }
    }

    #[test]
    fn room_wide_notice_round_trips_as_ephemeral_readable_groupchat() {
        let room: BareJid = "room@muc.example.test".parse().expect("room JID");
        let message = build_notice_message(
            &room,
            NoticeDelivery::RoomWide,
            Lang::from("nb-NO"),
            "Ana & Bea <3 ga beskjed.".to_owned(),
            &payload(),
        );
        let wire: Element = message.into();
        let parsed = Message::try_from(
            String::from(&wire)
                .parse::<Element>()
                .expect("serialized notice XML"),
        )
        .expect("ordinary message");
        assert_eq!(parsed.type_, MessageType::Groupchat);
        assert_eq!(parsed.from, Some(Jid::from(room)));
        assert_eq!(parsed.to, None);

        // A client need not parse the notice extension to display this.
        let (lang, body) = parsed
            .get_best_body(vec!["en"])
            .expect("readable message for a body-only client");
        assert_eq!(lang, Lang::from("nb-NO"));
        assert_eq!(body, "Ana & Bea <3 ga beskjed.");

        let notice = parsed
            .payloads
            .iter()
            .find(|e| e.name() == "notice" && e.ns() == NS_WADDLE_CALL_NOTICE)
            .expect("structured notice");
        assert_eq!(notice.attr("code"), Some("test-event"));
        let value = notice
            .get_child("value", NS_WADDLE_CALL_NOTICE)
            .expect("typed value");
        assert_eq!(value.attr("name"), Some("actor"));
        assert_eq!(value.text(), "Ana & Bea <3");
        assert!(has_hint(&parsed, Hint::NoStore));
        assert!(!has_hint(&parsed, Hint::NoCopy));
        assert!(!is_archivable(&parsed));
    }

    #[test]
    fn personal_notice_is_addressed_only_to_the_full_jid() {
        let room: BareJid = "room@muc.example.test".parse().expect("room JID");
        let recipient: FullJid = "ana@example.test/phone".parse().expect("full JID");
        let message = build_notice_message(
            &room,
            NoticeDelivery::Personal(&recipient),
            Lang::from("en"),
            "You have a notice.".to_owned(),
            &payload(),
        );
        let parsed = Message::try_from(Element::from(message)).expect("ordinary message");
        assert_eq!(parsed.type_, MessageType::Normal);
        assert_eq!(parsed.from, Some(Jid::from(room)));
        assert_eq!(parsed.to, Some(Jid::from(recipient)));
        assert_eq!(
            parsed.bodies.get("en").map(String::as_str),
            Some("You have a notice.")
        );
        assert!(has_hint(&parsed, Hint::NoStore));
        assert!(has_hint(&parsed, Hint::NoCopy));
        assert!(!is_archivable(&parsed));
    }

    #[test]
    fn durable_payload_round_trips_and_revalidates_identifiers() {
        let payload = payload();
        let encoded = serde_json::to_string(&payload).expect("serialize payload");
        assert_eq!(
            serde_json::from_str::<NoticePayload>(&encoded).expect("deserialize payload"),
            payload,
        );
        assert!(NoticeCode::new("").is_err());
        assert!(NoticeValueName::new("invalid name").is_err());
        assert!(serde_json::from_str::<NoticeCode>(r#""invalid code""#).is_err());
        assert!(serde_json::from_str::<NoticeValueName>(r#""""#).is_err());
    }
}
