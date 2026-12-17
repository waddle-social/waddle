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
//! - [`MeetingSweep`] archives rooms that are due and repairs what a crash
//!   between a calendar write and its room step left behind.
//!
//! The wire contract is `server/docs/specs/scheduled-meetings.md`.

mod lifecycle;
mod provision;
mod store;
mod sweep;

pub(crate) use provision::{MeetingRooms, PublishRefusal, ROOMS_PER_ORGANISER};
pub(crate) use sweep::{spawn, MeetingSweep, SweepReport};
