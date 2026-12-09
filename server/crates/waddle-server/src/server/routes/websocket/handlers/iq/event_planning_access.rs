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
use waddle_xmpp::muc::room_actor::{GetSnapshot, RoomActor};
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

/// `member`'s affiliation in the room `actor` runs.
pub(super) async fn room_affiliation(
    actor: &ActorRef<RoomActor>,
    member: &BareJid,
) -> Result<Affiliation, ()> {
    let snapshot = actor
        .ask(GetSnapshot)
        .reply_timeout(OWNER_BUDGET)
        .await
        .map_err(|_| ())?;
    Ok(snapshot.room.affiliation(member))
}
