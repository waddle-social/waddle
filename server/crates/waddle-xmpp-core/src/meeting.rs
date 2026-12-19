//! Scheduled meetings on the community calendar (`urn:waddle:meeting:0`).
//!
//! A calendar event resolves to the room its
//! `<workspace xmlns='urn:waddle:event-planning:0' room='…'/>` names. An
//! event whose master `<vevent/>` carries [`dedicated_room_marker`] asks the
//! service for a room of its own: the service creates a members-only room
//! `event-<uuid>@<muc service>` and writes it into the event.
//!
//! A dedicated room that is closed to new activity answers the refused
//! request with `<not-allowed/>` and [`archived_condition`].
//!
//! Cancelling the last remaining occurrence of an event is cancelling the
//! event: the publish that would do it is refused with `<not-acceptable/>`
//! and [`last_occurrence_condition`], and the client retracts the event.
//!
//! A publish that adds an attendee of another tenant of the same server to
//! an event with a dedicated room, where the calendar's tenant takes no
//! visitors, is refused with `<not-acceptable/>` and
//! [`visitors_disabled_condition`]; one that would list more of them than an
//! event may, with [`too_many_visitors_condition`]. An account's own server
//! lists [`VISITORS_FEATURE`] while such attendees can be invited.

use jid::{BareJid, DomainPart};
use minidom::Element;
use uuid::Uuid;

use crate::event_planning::NODE_EVENT_PLANNING;

/// Namespace of the meeting marker, the archived error condition and the
/// service discovery feature.
pub const NS_MEETING: &str = "urn:waddle:meeting:0";

/// Name of the marker a master `<vevent/>` carries to ask for a dedicated room.
pub const DEDICATED_ROOM: &str = "dedicated-room";

/// Name of the application error condition of an archived room.
pub const ARCHIVED: &str = "archived";

/// Name of the application error condition of a publish that would cancel
/// an event's last remaining occurrence.
pub const LAST_OCCURRENCE: &str = "last-occurrence";

/// Name of the application error condition of a publish that invites an
/// account of another tenant where visitors are not let in.
pub const VISITORS_DISABLED: &str = "visitors-disabled";

/// Name of the application error condition of a publish that invites more
/// accounts of other tenants than one event may.
pub const TOO_MANY_VISITORS: &str = "too-many-visitors";

/// Service discovery feature of an account's own server: a calendar event's
/// dedicated room can be opened to accounts of other communities the server
/// runs. Which communities those are is not said.
pub const VISITORS_FEATURE: &str = "urn:waddle:meeting:0#visitors";

/// Field of the Waddle room metadata form in a room's disco#info that says
/// whether the room is archived (`0` or `1`). Read-only: no configuration
/// form sets it.
pub const ROOMINFO_ARCHIVED_FIELD: &str = "{urn:waddle:roomconfig}archived";

/// What a room owner or administrator is told when they try to destroy or
/// delete a dedicated meeting room.
pub const DESTROY_REFUSAL: &str =
    "This room belongs to a calendar event. Cancel the event to remove it.";

/// Prefix of the localpart of a dedicated meeting room.
const ROOM_LOCALPART_PREFIX: &str = "event-";

/// `<dedicated-room xmlns='urn:waddle:meeting:0'/>`.
#[must_use]
pub fn dedicated_room_marker() -> Element {
    Element::builder(DEDICATED_ROOM, NS_MEETING).build()
}

/// `<archived xmlns='urn:waddle:meeting:0'/>`, the application condition
/// that accompanies `<not-allowed/>` from an archived room.
#[must_use]
pub fn archived_condition() -> Element {
    Element::builder(ARCHIVED, NS_MEETING).build()
}

/// Whether `element` is [`archived_condition`].
#[must_use]
pub fn is_archived_condition(element: &Element) -> bool {
    element.is(ARCHIVED, NS_MEETING)
}

/// `<last-occurrence xmlns='urn:waddle:meeting:0'/>`, the application
/// condition that accompanies `<not-acceptable/>` when a publish would cancel
/// the last remaining occurrence of an event.
#[must_use]
pub fn last_occurrence_condition() -> Element {
    Element::builder(LAST_OCCURRENCE, NS_MEETING).build()
}

/// Whether `element` is [`last_occurrence_condition`].
#[must_use]
pub fn is_last_occurrence_condition(element: &Element) -> bool {
    element.is(LAST_OCCURRENCE, NS_MEETING)
}

/// `<visitors-disabled xmlns='urn:waddle:meeting:0'/>`, the application
/// condition that accompanies `<not-acceptable/>` when a publish would
/// invite an account of another tenant of the server into an event's
/// dedicated room and the event's tenant does not let visitors in.
#[must_use]
pub fn visitors_disabled_condition() -> Element {
    Element::builder(VISITORS_DISABLED, NS_MEETING).build()
}

/// Whether `element` is [`visitors_disabled_condition`].
#[must_use]
pub fn is_visitors_disabled_condition(element: &Element) -> bool {
    element.is(VISITORS_DISABLED, NS_MEETING)
}

/// `<too-many-visitors xmlns='urn:waddle:meeting:0'/>`, the application
/// condition that accompanies `<not-acceptable/>` when a publish would
/// invite more accounts of other tenants into an event's dedicated room than
/// one event may.
#[must_use]
pub fn too_many_visitors_condition() -> Element {
    Element::builder(TOO_MANY_VISITORS, NS_MEETING).build()
}

/// Whether `element` is [`too_many_visitors_condition`].
#[must_use]
pub fn is_too_many_visitors_condition(element: &Element) -> bool {
    element.is(TOO_MANY_VISITORS, NS_MEETING)
}

/// The identity of one dedicated meeting room: minted by the service when
/// the room is created and never used again, so nothing keyed by it can be
/// reached through a later room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeetingRoomId(Uuid);

impl MeetingRoomId {
    /// A new identity.
    #[must_use]
    pub fn mint() -> Self {
        Self(Uuid::new_v4())
    }

    /// The identity `uuid` names.
    #[must_use]
    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// The UUID of this identity.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }

    /// The node the room's planning items are stored under. Keyed by the
    /// identity, not the address, so nothing of an earlier room is read.
    #[must_use]
    pub fn planning_node(self) -> String {
        format!("{NODE_EVENT_PLANNING}:{}", self.0)
    }

    /// The localpart of the room, which is also its channel id:
    /// `event-<uuid>`.
    #[must_use]
    pub fn localpart(self) -> String {
        format!("{ROOM_LOCALPART_PREFIX}{}", self.0.as_hyphenated())
    }

    /// The identity a room localpart or channel id names, when it has the
    /// shape [`Self::localpart`] writes.
    #[must_use]
    pub fn from_localpart(localpart: &str) -> Option<Self> {
        let uuid = localpart.strip_prefix(ROOM_LOCALPART_PREFIX)?;
        let parsed = Uuid::try_parse(uuid).ok()?;
        // Only the canonical spelling: one room, one address.
        (parsed.as_hyphenated().to_string() == uuid).then_some(Self(parsed))
    }

    /// The room's address at the MUC service `muc_domain`.
    #[must_use]
    pub fn room_jid(self, muc_domain: &DomainPart) -> Option<BareJid> {
        format!("{}@{muc_domain}", self.localpart()).parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_room_identity_round_trips_through_its_localpart() {
        let id = MeetingRoomId::mint();
        let localpart = id.localpart();
        assert!(localpart.starts_with("event-"));
        assert_eq!(MeetingRoomId::from_localpart(&localpart), Some(id));
        let service: BareJid = "muc.example.test".parse().expect("service");
        let room = id.room_jid(&service.domain().to_owned()).expect("room");
        assert_eq!(room.node().map(|node| node.to_string()), Some(localpart));
        assert_eq!(room.domain().as_str(), "muc.example.test");
    }

    #[test]
    fn other_localparts_name_no_meeting_room() {
        for localpart in [
            "general",
            "event-london",
            "event-",
            "EVENT-4f0c6c1e-6c0b-4b9a-9d0f-0d6a3f6d2b11",
            "event-4F0C6C1E-6C0B-4B9A-9D0F-0D6A3F6D2B11",
            "event-4f0c6c1e6c0b4b9a9d0f0d6a3f6d2b11",
        ] {
            assert_eq!(
                MeetingRoomId::from_localpart(localpart),
                None,
                "{localpart}"
            );
        }
    }

    #[test]
    fn the_archived_condition_is_recognised() {
        assert!(is_archived_condition(&archived_condition()));
        assert!(!is_archived_condition(&dedicated_room_marker()));
    }

    #[test]
    fn the_last_occurrence_condition_is_recognised() {
        assert!(is_last_occurrence_condition(&last_occurrence_condition()));
        assert!(!is_last_occurrence_condition(&archived_condition()));
    }

    #[test]
    fn the_visitor_conditions_are_told_apart() {
        assert!(is_visitors_disabled_condition(
            &visitors_disabled_condition()
        ));
        assert!(!is_visitors_disabled_condition(
            &too_many_visitors_condition()
        ));
        assert!(is_too_many_visitors_condition(
            &too_many_visitors_condition()
        ));
        assert!(!is_too_many_visitors_condition(
            &visitors_disabled_condition()
        ));
    }
}
