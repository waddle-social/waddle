//! Waddle participant notices are ordinary room messages with a readable
//! body and a structured code and values for localized client rendering.

use jid::{BareJid, FullJid, Jid};
use minidom::Element;
use serde::{Deserialize, Serialize};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

use super::xep0334::{add_hint, Hint};

pub const NS_WADDLE_CALL_NOTICE: &str = "urn:waddle:call-notice:0";

/// A stable notice identifier, owned by the feature that defines the notice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NoticeCode(String);

impl NoticeCode {
    pub fn call_ended_by_owner() -> Self {
        Self("call-ended-by-owner".to_owned())
    }

    pub fn new(value: &str) -> Result<Self, InvalidNoticeIdentifier> {
        Self::try_from(value.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NoticeCode {
    type Error = InvalidNoticeIdentifier;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate_identifier(&value)?;
        Ok(Self(value))
    }
}

/// The name of a value in a notice's structured form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NoticeValueName(String);

impl NoticeValueName {
    pub fn initiator() -> Self {
        Self("initiator".to_owned())
    }

    pub fn sid() -> Self {
        Self("sid".to_owned())
    }

    pub fn new(value: &str) -> Result<Self, InvalidNoticeIdentifier> {
        Self::try_from(value.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NoticeValueName {
    type Error = InvalidNoticeIdentifier;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        validate_identifier(&value)?;
        Ok(Self(value))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid call notice identifier")]
pub struct InvalidNoticeIdentifier;

fn validate_identifier(value: &str) -> Result<(), InvalidNoticeIdentifier> {
    let mut bytes = value.bytes();
    if bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
    {
        Ok(())
    } else {
        Err(InvalidNoticeIdentifier)
    }
}

/// A plain-text argument for client-side interpolation, not XML or markup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NoticeValueText(String);

impl NoticeValueText {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeValue {
    pub name: NoticeValueName,
    pub value: NoticeValueText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticePayload {
    pub code: NoticeCode,
    pub values: Vec<NoticeValue>,
}

impl NoticePayload {
    pub fn to_element(&self) -> Element {
        let mut builder = Element::builder("notice", NS_WADDLE_CALL_NOTICE).attr(
            minidom::rxml::xml_ncname!("code").to_owned(),
            self.code.as_str(),
        );
        for value in &self.values {
            builder = builder.append(
                Element::builder("value", NS_WADDLE_CALL_NOTICE)
                    .attr(
                        minidom::rxml::xml_ncname!("name").to_owned(),
                        value.name.as_str(),
                    )
                    .append(value.value.as_str())
                    .build(),
            );
        }
        builder.build()
    }
}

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
