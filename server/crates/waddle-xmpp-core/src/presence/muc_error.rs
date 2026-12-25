//! Waddle room errors supplement the RFC 6120 defined condition. Both
//! XEP-0045 §7.2 join and §7.6 nickname errors can carry the same MUC
//! `<x/>`, and Muji updates can carry it too.

use minidom::Element;
use serde::Serialize;

use crate::waddle_call_admission::{KNOCK_REQUIRED, NS_CALL_ADMISSION};

const NS: &str = "urn:waddle:muc:0";
const JOIN: &str = "join-rejected";
const UPDATE: &str = "update-rejected";

/// Which operation the room rejected, independent of the error condition.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MucPresenceErrorKind {
    /// The room refused a join request.
    Join,
    /// The room refused a presence update, including an unavailable presence.
    Update,
}

impl MucPresenceErrorKind {
    /// Read an RFC 6120 §8.3.4 application condition. Other services may
    /// not provide this distinction, so absence is never a join failure.
    #[must_use]
    pub fn from_condition(namespace: &str, name: &str) -> Option<Self> {
        match (namespace, name) {
            (NS, JOIN) => Some(Self::Join),
            // An error carries one application condition. The waiting room's
            // own one takes that place, and only a call marker gets it.
            (NS, UPDATE) | (NS_CALL_ADMISSION, KNOCK_REQUIRED) => Some(Self::Update),
            _ => None,
        }
    }
}

impl From<MucPresenceErrorKind> for Element {
    fn from(kind: MucPresenceErrorKind) -> Self {
        let name = match kind {
            MucPresenceErrorKind::Join => JOIN,
            MucPresenceErrorKind::Update => UPDATE,
        };
        Element::builder(name, NS).build()
    }
}
