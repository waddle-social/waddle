//! Keeping the user's rooms in step with a followed Space.
//!
//! A change to a Space's listing, whether told by a PubSub notification
//! (XEP-0060 §7.1 item and §7.2 retract notifications) or found when the
//! Space is read again, is the difference between what the client last
//! applied and the listing. Applying the same change twice does nothing the
//! second time.

use jid::BareJid;

use crate::discovery::SpaceNode;
use crate::pep::NS_BOOKMARKS;
use crate::pubsub_event::{PubsubEvent, PubsubEventPayload};

use super::address::SpaceAddress;
use super::space_read::{conference_name, room_jid};
use super::types::FollowedRoom;

/// What a listing gained, lost and renamed since the rooms last applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceRoomDiff {
    /// Rooms the listing has that `known` lacked.
    pub added: Vec<FollowedRoom>,
    /// Rooms `known` had that the listing lacks.
    pub removed: Vec<BareJid>,
    /// Rooms in both whose listed name differs; the listing's name.
    pub renamed: Vec<FollowedRoom>,
}

impl SpaceRoomDiff {
    /// Whether the listing is what was last applied.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.renamed.is_empty()
    }
}

/// The difference between the rooms last applied and a fresh listing. A
/// room whose listing gives it no name keeps the name it had.
#[must_use]
pub fn diff_space_rooms(known: &[FollowedRoom], listed: &[FollowedRoom]) -> SpaceRoomDiff {
    let mut diff = SpaceRoomDiff::default();
    for room in listed {
        match known.iter().find(|candidate| candidate.jid == room.jid) {
            None => diff.added.push(room.clone()),
            Some(before) if room.name.is_some() && room.name != before.name => {
                diff.renamed.push(room.clone());
            }
            Some(_) => {}
        }
    }
    diff.removed = known
        .iter()
        .filter(|room| !listed.iter().any(|candidate| candidate.jid == room.jid))
        .map(|room| room.jid.clone())
        .collect();
    diff
}

/// A room change a followed Space published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceRoomChange {
    /// The Space that notified.
    pub space: SpaceAddress,
    /// Rooms published (new, or with a new name).
    pub upserts: Vec<FollowedRoom>,
    /// Rooms retracted.
    pub retracts: Vec<BareJid>,
}

/// Read a PubSub notification as a change to a Space's rooms. Items that are
/// not room bookmarks (images, anything else) and malformed ones are
/// ignored. `None` when the event names no sender or holds no room change.
#[must_use]
pub fn space_room_change(event: &PubsubEvent) -> Option<SpaceRoomChange> {
    let service = event.from.as_ref()?.to_bare();
    let node = SpaceNode::try_new(event.node.clone())?;
    let mut change = SpaceRoomChange {
        space: SpaceAddress { service, node },
        upserts: Vec::new(),
        retracts: Vec::new(),
    };
    for item in &event.items {
        let Some(jid) = item.id.as_deref().and_then(room_jid) else {
            continue;
        };
        if item.retracted {
            change.retracts.push(jid);
            continue;
        }
        let PubsubEventPayload::Opaque { element } = &item.payload else {
            continue;
        };
        if !element.is("conference", NS_BOOKMARKS) {
            continue;
        }
        change.upserts.push(FollowedRoom {
            jid,
            name: conference_name(element),
        });
    }
    (!change.upserts.is_empty() || !change.retracts.is_empty()).then_some(change)
}

/// The listing a notification leaves: the rooms last applied, less those
/// retracted, with published rooms added or renamed.
pub(super) fn apply_change(known: &[FollowedRoom], change: &SpaceRoomChange) -> Vec<FollowedRoom> {
    let mut next: Vec<FollowedRoom> = known
        .iter()
        .filter(|room| !change.retracts.contains(&room.jid))
        .cloned()
        .collect();
    for upsert in &change.upserts {
        if change.retracts.contains(&upsert.jid) {
            continue;
        }
        match next.iter_mut().find(|room| room.jid == upsert.jid) {
            Some(room) => {
                if upsert.name.is_some() {
                    room.name.clone_from(&upsert.name);
                }
            }
            None => next.push(upsert.clone()),
        }
    }
    next
}
