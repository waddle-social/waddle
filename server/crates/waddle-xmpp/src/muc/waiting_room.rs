//! The waiting-room level of a room's calls (#3336): whom a moderator lets in
//! one by one.
//!
//! The level is kept on the room's catalog row only. It is not part of
//! [`RoomConfig`](super::RoomConfig): a room actor holds a copy of its
//! configuration that can lag another replica's, and a save from such a copy
//! would lower the level.

use minidom::Element;
use serde::{Deserialize, Serialize};

use crate::xep::xep0004::{Field, FieldOption, FieldType, NS_DATA_FORMS};

/// The field carrying the level in the XEP-0045 owner configuration form and
/// in the room metadata of its disco#info, in Clark notation (XEP-0068 §3.4).
pub const FIELD_WAITING_ROOM: &str = "{urn:waddle:roomconfig}waitingroom";

/// Who waits for a moderator before entering a room's call: a greater level
/// holds everyone a lesser one does. Guests wait at every level.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WaitingRoomLevel {
    /// Guests only.
    Off,
    /// Guests, and visitors from other tenants without a lasting role in
    /// the room.
    #[default]
    Outsiders,
    /// Everyone but the room's moderators.
    Everyone,
}

/// A value that names no [`WaitingRoomLevel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a waiting-room level")]
pub struct UnknownWaitingRoomLevel;

impl WaitingRoomLevel {
    /// Every level, in order.
    pub const ALL: [Self; 3] = [Self::Off, Self::Outsiders, Self::Everyone];

    /// The value on the wire and in storage.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Outsiders => "outsiders",
            Self::Everyone => "everyone",
        }
    }

    /// What a person choosing the level reads.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Only guests wait",
            Self::Outsiders => "Guests and outside visitors wait",
            Self::Everyone => "Everyone except moderators waits",
        }
    }

    /// This level as a choice of a `list-single` field.
    pub fn option(self) -> FieldOption {
        FieldOption::with_label(self.label(), self.as_str())
    }

    /// The owner configuration field offering every level, with this one
    /// chosen.
    pub fn config_field(self) -> Field {
        Self::ALL.into_iter().fold(
            Field::new(FIELD_WAITING_ROOM, FieldType::ListSingle)
                .with_label("Call waiting room (not active yet)")
                .with_value(self.as_str()),
            |field, level| field.add_option(level.option()),
        )
    }

    /// The level a submitted owner configuration `form` sets, `None` when it
    /// does not name the field. A field that is given more than once, or with
    /// anything but one known value, is refused.
    pub fn from_config_form(form: &Element) -> Result<Option<Self>, UnknownWaitingRoomLevel> {
        let mut fields = form.children().filter(|child| {
            child.is("field", NS_DATA_FORMS) && child.attr("var") == Some(FIELD_WAITING_ROOM)
        });
        let Some(field) = fields.next() else {
            return Ok(None);
        };
        let mut values = field
            .children()
            .filter(|child| child.is("value", NS_DATA_FORMS));
        match (values.next(), values.next(), fields.next()) {
            (Some(value), None, None) => value.text().parse().map(Some),
            _ => Err(UnknownWaitingRoomLevel),
        }
    }
}

impl std::str::FromStr for WaitingRoomLevel {
    type Err = UnknownWaitingRoomLevel;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|level| level.as_str() == value)
            .ok_or(UnknownWaitingRoomLevel)
    }
}

impl std::fmt::Display for WaitingRoomLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
