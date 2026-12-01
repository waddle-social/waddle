//! Reading what a Space lists (XEP-0503 §5.4: its items are XEP-0402
//! bookmarks).

use jid::BareJid;
use minidom::Element;

use crate::discovery::ids::next_id;
use crate::error::ClientResult;
use crate::pep::NS_BOOKMARKS;
use crate::pubsub::{build_pubsub_items_iq, parse_pubsub_items_result};
use crate::push::CommandDriver;

use super::address::SpaceAddress;
use super::types::FollowedRoom;

/// Most rooms one listing holds.
pub(super) const MAX_LISTED: usize = 256;

/// Read the rooms a Space lists. Items that are not room bookmarks (the
/// Space's images, anything else) are ignored, and a room listed twice is
/// kept once.
pub(super) async fn fetch_space_rooms<D: CommandDriver>(
    driver: &D,
    address: &SpaceAddress,
) -> ClientResult<Vec<FollowedRoom>> {
    let iq = build_pubsub_items_iq(
        &format!("space-items-{}", next_id()),
        Some(&address.service),
        address.node.as_str(),
        None,
    );
    let reply = driver.send_iq(iq).await?;
    Ok(parse_space_rooms(&reply))
}

pub(super) fn parse_space_rooms(reply: &Element) -> Vec<FollowedRoom> {
    let mut rooms: Vec<FollowedRoom> = Vec::new();
    for item in parse_pubsub_items_result(reply) {
        let Some(conference) = item.payload("conference", NS_BOOKMARKS) else {
            continue;
        };
        let Some(jid) = room_jid(&item.id) else {
            continue;
        };
        if rooms.iter().any(|room| room.jid == jid) || rooms.len() >= MAX_LISTED {
            continue;
        }
        rooms.push(FollowedRoom {
            jid,
            name: conference_name(conference),
        });
    }
    rooms
}

/// A bare JID with a localpart: a room is never addressed by an occupant JID.
pub(super) fn room_jid(value: &str) -> Option<BareJid> {
    let jid: BareJid = value.trim().parse().ok()?;
    jid.node().is_some().then_some(jid)
}

/// The `name` of a `<conference/>`, when it has a non-blank one.
pub(super) fn conference_name(conference: &Element) -> Option<String> {
    conference
        .attr("name")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}
