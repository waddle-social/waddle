//! Changes to a room's waiting-room level in its tenant's audit trail
//! (#3336). A raise for one call is a call event
//! ([`CallAuditEvent::HostRaiseWaitingRoom`](super::CallAuditEvent)).

use jid::BareJid;
use serde::Serialize;
use uuid::Uuid;
use waddle_xmpp::muc::WaitingRoomLevel;

use super::implementation::{insert_record, AuditKind, InsertRecord};
use super::{current_trace_id, AuditActor, AuditTrailError, AuditTrailStore};
use crate::db::WriteTransaction;

/// The owner's new level of a room, with the one it replaces.
pub(crate) struct RoomWaitingLevelChange<'a> {
    pub(crate) room: &'a BareJid,
    pub(crate) actor: &'a AuditActor,
    pub(crate) from: WaitingRoomLevel,
    pub(crate) to: WaitingRoomLevel,
}

#[derive(Serialize)]
struct Payload<'a> {
    actor: &'a AuditActor,
    from: WaitingRoomLevel,
    to: WaitingRoomLevel,
}

impl AuditTrailStore {
    /// Append `change` in `tx`, the transaction that makes it. The record
    /// names the room and no call: the setting outlives every call.
    pub(crate) fn append_room_waiting_level(
        tx: &mut WriteTransaction<'_, '_>,
        occurred_at_ms: i64,
        change: &RoomWaitingLevelChange<'_>,
    ) -> Result<(), AuditTrailError> {
        let record_id = Uuid::new_v4();
        insert_record(
            tx,
            InsertRecord {
                record_id,
                occurred_at_ms,
                kind: AuditKind::Call,
                event_type: "room_waiting_level_changed",
                room: Some(change.room),
                space: None,
                call_id: None,
                binding_id: None,
                payload_json: serde_json::to_string(&Payload {
                    actor: change.actor,
                    from: change.from,
                    to: change.to,
                })?,
                correlation_id: record_id.to_string(),
                trace_id: current_trace_id(),
            },
        )
    }
}
