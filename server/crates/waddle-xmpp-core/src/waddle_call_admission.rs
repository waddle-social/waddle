//! Room-call waiting room payloads that the server and clients share
//! (`server/docs/specs/call-admission.md`).

use chrono::{DateTime, SecondsFormat, Utc};
use minidom::rxml::xml_ncname;
use minidom::Element;

/// Namespace of the call admission protocol.
pub const NS_CALL_ADMISSION: &str = "urn:waddle:call-admission:0";

/// Application condition of a refusal that a knock can lift.
pub const KNOCK_REQUIRED: &str = "knock-required";

/// A payload that is not a well-formed call admission message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Malformed call admission payload.")]
pub struct InvalidCallAdmission;

/// What a held account asks of the room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Ask to be let in. In an IQ `get`, only read where the knock stands.
    Knock,
    /// Take the knock back.
    Withdraw,
}

impl TryFrom<&Element> for Request {
    type Error = InvalidCallAdmission;

    fn try_from(element: &Element) -> Result<Self, Self::Error> {
        if !empty(element) || element.attrs().iter().next().is_some() {
            return Err(InvalidCallAdmission);
        }
        match element.name() {
            "knock" => Ok(Self::Knock),
            "withdraw" => Ok(Self::Withdraw),
            _ => Err(InvalidCallAdmission),
        }
    }
}

impl From<Request> for Element {
    fn from(request: Request) -> Self {
        let name = match request {
            Request::Knock => "knock",
            Request::Withdraw => "withdraw",
        };
        Element::builder(name, NS_CALL_ADMISSION).build()
    }
}

/// Where an account's knock stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnockStatus {
    /// A moderator has yet to answer.
    Waiting {
        /// When the knock runs out.
        expires: DateTime<Utc>,
    },
    /// The account can join. Also the answer to somebody who is not held.
    Admitted,
    /// A moderator turned the account away.
    Denied,
    /// Nobody answered in time.
    Expired,
    /// The account has no knock in this call.
    None,
}

impl From<KnockStatus> for Element {
    fn from(status: KnockStatus) -> Self {
        let name = match status {
            KnockStatus::Waiting { .. } => "waiting",
            KnockStatus::Admitted => "admitted",
            KnockStatus::Denied => "denied",
            KnockStatus::Expired => "expired",
            KnockStatus::None => "none",
        };
        let builder = Element::builder("knock", NS_CALL_ADMISSION)
            .attr(xml_ncname!("status").to_owned(), name);
        match status {
            KnockStatus::Waiting { expires } => builder
                .attr(
                    xml_ncname!("expires").to_owned(),
                    expires.to_rfc3339_opts(SecondsFormat::AutoSi, true),
                )
                .build(),
            _ => builder.build(),
        }
    }
}

impl TryFrom<&Element> for KnockStatus {
    type Error = InvalidCallAdmission;

    fn try_from(element: &Element) -> Result<Self, Self::Error> {
        if !element.is("knock", NS_CALL_ADMISSION) || !empty(element) {
            return Err(InvalidCallAdmission);
        }
        let expires = element.attr("expires");
        let count = element.attrs().iter().count();
        match (element.attr("status"), expires, count) {
            (Some("waiting"), Some(expires), 2) => Ok(Self::Waiting {
                expires: DateTime::parse_from_rfc3339(expires)
                    .map_err(|_| InvalidCallAdmission)?
                    .with_timezone(&Utc),
            }),
            (Some("admitted"), None, 1) => Ok(Self::Admitted),
            (Some("denied"), None, 1) => Ok(Self::Denied),
            (Some("expired"), None, 1) => Ok(Self::Expired),
            (Some("none"), None, 1) => Ok(Self::None),
            _ => Err(InvalidCallAdmission),
        }
    }
}

/// Application condition of a refusal that a knock can lift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnockRequired;

impl From<KnockRequired> for Element {
    fn from(_: KnockRequired) -> Self {
        Element::builder(KNOCK_REQUIRED, NS_CALL_ADMISSION).build()
    }
}

impl TryFrom<&Element> for KnockRequired {
    type Error = InvalidCallAdmission;

    fn try_from(element: &Element) -> Result<Self, Self::Error> {
        if element.is(KNOCK_REQUIRED, NS_CALL_ADMISSION)
            && empty(element)
            && element.attrs().iter().next().is_none()
        {
            Ok(Self)
        } else {
            Err(InvalidCallAdmission)
        }
    }
}

fn empty(element: &Element) -> bool {
    element.ns() == NS_CALL_ADMISSION
        && element.children().next().is_none()
        && element.text().trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_round_trip() {
        for request in [Request::Knock, Request::Withdraw] {
            assert_eq!(Request::try_from(&Element::from(request)), Ok(request));
        }
        let wire: Element = "<knock xmlns='urn:waddle:call-admission:0' status='waiting' expires='2026-12-24T18:05:00Z'/>"
            .parse().expect("wire knock");
        let waiting = KnockStatus::try_from(&wire).expect("waiting reply");
        assert!(matches!(waiting, KnockStatus::Waiting { .. }));
        assert_eq!(Element::from(waiting), wire);
        for status in [
            KnockStatus::Admitted,
            KnockStatus::Denied,
            KnockStatus::Expired,
            KnockStatus::None,
        ] {
            assert_eq!(KnockStatus::try_from(&Element::from(status)), Ok(status));
        }
        assert_eq!(
            KnockRequired::try_from(&Element::from(KnockRequired)),
            Ok(KnockRequired)
        );
    }

    #[test]
    fn rejects_meaning_changes() {
        for xml in [
            "<knock xmlns='urn:waddle:call-admission:0' extra='1'/>",
            "<withdraw xmlns='urn:waddle:call-admission:0'><extra/></withdraw>",
            "<knock xmlns='urn:waddle:call-admission:0'>password</knock>",
            "<knock xmlns='urn:waddle:call-admission:0' status='waiting'/>",
            "<knock xmlns='urn:waddle:call-admission:0' status='waiting' expires='yesterday'/>",
            "<knock xmlns='urn:waddle:call-admission:0' status='approved'/>",
            "<knock xmlns='urn:waddle:call-admission:0' status='admitted' expires='2026-12-24T18:05:00Z'/>",
        ] {
            let element = xml.parse().expect("XML");
            assert!(Request::try_from(&element).is_err(), "{xml}");
            assert!(KnockStatus::try_from(&element).is_err(), "{xml}");
        }
    }
}
