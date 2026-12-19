//! Dedicated meeting rooms (`urn:waddle:meeting:0`): the private room the
//! server provisions for a community calendar event that asks for one.
//!
//! The room is a managed channel of type `meeting` whose lifecycle lives on
//! its `channels` row. This module owns that lifecycle end to end:
//!
//! - [`MeetingRooms::prepare`] checks and stamps an event before it is
//!   stored; [`MeetingRooms::published`] and [`MeetingRooms::retracted`]
//!   follow the calendar write with the room's provisioning or the cancel
//!   rule, and the event's audit record.
//! - [`cancels_the_last_occurrence`] is the rule that refuses a publish which
//!   would cancel an event's last remaining occurrence, for every calendar
//!   event, with a room or without.
//! - [`MeetingSweep`] archives rooms that are due and repairs what a crash
//!   between a calendar write and its room step left behind.
//!
//! The wire contract is `server/docs/specs/scheduled-meetings.md`.

use jid::BareJid;
use waddle_xmpp::Affiliation;
use waddle_xmpp_core::meeting::MeetingRoomId;

use crate::server::tenant_routing::TenantHostResolver;

mod lifecycle;
mod provision;
mod store;
mod sweep;

pub(crate) use lifecycle::cancels_the_last_occurrence;
pub(crate) use provision::{MeetingRooms, PublishRefusal, ROOMS_PER_ORGANISER};
pub(crate) use sweep::{spawn, MeetingSweep, SweepReport};

/// Whether raising `account` from the standing `held` to `affiliation` in
/// `room` would let a visitor into a dedicated meeting room while the room's
/// tenant lets none in, or its settings cannot be read. The rule a publish
/// of the event follows, for the room's owners, who write its affiliations
/// by hand (`muc#admin`). A standing can always be lowered, kept, or turned
/// into a ban. The admin console's commands take no account of another
/// tenant at all.
pub(crate) fn refuses_visitor(
    resolver: &TenantHostResolver,
    room: &BareJid,
    account: &BareJid,
    held: Affiliation,
    affiliation: Affiliation,
) -> bool {
    affiliation >= Affiliation::Member
        && affiliation > held
        && room
            .node()
            .is_some_and(|name| MeetingRoomId::from_localpart(name.as_str()).is_some())
        && resolver
            .host_of_visitor(room, account)
            .is_some_and(|host| !resolver.lets_visitors_in(&host.tenant_id))
}
