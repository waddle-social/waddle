//! Structured call notice payloads shared by the server and clients.

use jid::BareJid;
use minidom::Element;
use serde::{Deserialize, Serialize};

/// Namespace of a call notice payload.
pub const NS_WADDLE_CALL_NOTICE: &str = "urn:waddle:call-notice:0";

/// A stable notice identifier, owned by the feature that defines the notice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NoticeCode(String);

impl NoticeCode {
    /// The SFU accepted a mute of this device's audio by a room moderator.
    #[must_use]
    pub fn muted_by_moderator() -> Self {
        Self("muted-by-moderator".to_owned())
    }

    /// A moderator removed this account from the current call only.
    #[must_use]
    pub fn removed_by_moderator() -> Self {
        Self("removed-by-moderator".to_owned())
    }

    /// The tenant owner ended the call.
    #[must_use]
    pub fn call_ended_by_owner() -> Self {
        Self("call-ended-by-owner".to_owned())
    }

    /// A deployment operator ended the call.
    #[must_use]
    pub fn call_ended_by_operator() -> Self {
        Self("call-ended-by-operator".to_owned())
    }

    /// An account started to wait for a call.
    #[must_use]
    pub fn knock_waiting() -> Self {
        Self("knock-waiting".to_owned())
    }

    /// An account stopped waiting for a call.
    #[must_use]
    pub fn knock_closed() -> Self {
        Self("knock-closed".to_owned())
    }

    /// This device is waiting for admission.
    #[must_use]
    pub fn admission_waiting() -> Self {
        Self("admission-waiting".to_owned())
    }

    /// This device can join the call.
    #[must_use]
    pub fn admission_granted() -> Self {
        Self("admission-granted".to_owned())
    }

    /// A moderator denied admission.
    #[must_use]
    pub fn admission_denied() -> Self {
        Self("admission-denied".to_owned())
    }

    /// The wait for admission expired.
    #[must_use]
    pub fn admission_unanswered() -> Self {
        Self("admission-unanswered".to_owned())
    }

    /// The call ended while this device waited.
    #[must_use]
    pub fn admission_call_ended() -> Self {
        Self("admission-call-ended".to_owned())
    }

    /// Validate a wire identifier.
    ///
    /// # Errors
    /// Returns an error if the identifier has an invalid character or is empty.
    pub fn new(value: &str) -> Result<Self, InvalidNoticeIdentifier> {
        Self::try_from(value.to_owned())
    }

    /// Borrow the wire text.
    #[must_use]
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
    /// The person responsible for the action described by the notice.
    #[must_use]
    pub fn actor() -> Self {
        Self("actor".to_owned())
    }

    /// The bare JID of the person who started a 1:1 call.
    #[must_use]
    pub fn initiator() -> Self {
        Self("initiator".to_owned())
    }

    /// The Jingle session ID of a 1:1 call.
    #[must_use]
    pub fn sid() -> Self {
        Self("sid".to_owned())
    }

    /// The bare JID of the account that waited.
    #[must_use]
    pub fn account() -> Self {
        Self("account".to_owned())
    }

    /// How a call's wait ended.
    #[must_use]
    pub fn outcome() -> Self {
        Self("outcome".to_owned())
    }

    /// Validate a wire identifier.
    ///
    /// # Errors
    /// Returns an error if the identifier has an invalid character or is empty.
    pub fn new(value: &str) -> Result<Self, InvalidNoticeIdentifier> {
        Self::try_from(value.to_owned())
    }

    /// Borrow the wire text.
    #[must_use]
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

/// A notice code or value name was empty or malformed.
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
    /// Wrap a plain-text argument.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the wire text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A named notice argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeValue {
    /// Identifier used for localized interpolation.
    pub name: NoticeValueName,
    /// Plain-text argument for the named value.
    pub value: NoticeValueText,
}

/// The structured portion of a call notice message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticePayload {
    /// Stable identifier for the notice.
    pub code: NoticeCode,
    /// Named interpolation values in wire order.
    pub values: Vec<NoticeValue>,
}

impl NoticePayload {
    /// Parse a notice from a bare sender on a normal or groupchat message.
    /// Consumers verify the addresses against the active call.
    #[must_use]
    pub fn from_message(message: &Element) -> Option<Self> {
        let notice = message.get_child("notice", NS_WADDLE_CALL_NOTICE)?;
        if !matches!(message.attr("type"), None | Some("normal" | "groupchat")) {
            return None;
        }
        BareJid::new(message.attr("from")?).ok()?;
        let code = NoticeCode::new(notice.attr("code")?).ok()?;
        let mut values = Vec::new();
        for value in notice.children() {
            if !value.is("value", NS_WADDLE_CALL_NOTICE) || value.children().next().is_some() {
                return None;
            }
            values.push(NoticeValue {
                name: NoticeValueName::new(value.attr("name")?).ok()?,
                value: NoticeValueText::new(value.text()),
            });
        }
        Some(Self { code, values })
    }

    /// Build the structured XML child of a notice message.
    #[must_use]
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
