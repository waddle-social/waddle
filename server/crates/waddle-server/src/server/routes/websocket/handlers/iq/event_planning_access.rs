//! Room-incarnation scoped authorization for private event workspaces.
//!
//! A single owner-actor snapshot binds affiliation and the immutable room
//! lifecycle. A stale request can only write its former lifecycle's backing
//! node; a room recreated at the same JID cannot read that data.
use std::time::Duration;

use jid::{BareJid, FullJid};
use kameo::actor::ActorRef;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use waddle_xmpp::muc::room_actor::{GetSnapshot, RoomActor, RoomSnapshot};
use waddle_xmpp::Affiliation;
use waddle_xmpp_core::event_planning::NODE_EVENT_PLANNING;

const OWNER_BUDGET: Duration = Duration::from_secs(4);

/// Immutable room incarnation, independent of membership revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPlanningGeneration(pub(crate) Uuid);

/// One atomic owner snapshot used for both access and backing-node selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPlanningAccess {
    pub affiliation: Affiliation,
    pub(crate) generation: EventPlanningGeneration,
}

impl EventPlanningAccess {
    pub(super) fn storage_node(self) -> String {
        format!("{NODE_EVENT_PLANNING}:{}", self.generation.0)
    }
}

pub(super) fn is_private_event_room(room: &BareJid) -> bool {
    room.node()
        .is_some_and(|node| node.as_str().starts_with("event-"))
}

/// Snapshot affiliation and room incarnation in a single room-actor turn.
pub(super) async fn local_event_planning_access(
    actor: &ActorRef<RoomActor>,
    requester: &FullJid,
) -> Result<EventPlanningAccess, ()> {
    let snapshot = actor
        .ask(GetSnapshot)
        .reply_timeout(OWNER_BUDGET)
        .await
        .map_err(|_| ())?;
    let generation = snapshot
        .durable_coordinates
        .map(|coordinates| coordinates.lifecycle.as_uuid())
        .unwrap_or_else(|| snapshot.occupancy_incarnation.as_uuid());
    Ok(EventPlanningAccess {
        affiliation: snapshot.room.affiliation(&requester.to_bare()),
        generation: EventPlanningGeneration(generation),
    })
}

/// A snapshot of the room `actor` runs, within the owner budget.
pub(super) async fn room_snapshot(actor: &ActorRef<RoomActor>) -> Result<RoomSnapshot, ()> {
    actor
        .ask(GetSnapshot)
        .reply_timeout(OWNER_BUDGET)
        .await
        .map_err(|_| ())
}
