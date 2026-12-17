//! Scheduled meetings in a tenant's audit trail (`kind = 'meeting'`).
//!
//! Two families of records. An event record says a community calendar event
//! was scheduled, edited or cancelled, and by whom. A room record says the
//! event's dedicated room was created, archived or removed; it is appended
//! in the transaction that changes the room's channel row.
//!
//! No record carries the event's text: an event is named by its item id and
//! its room by its address.

use jid::BareJid;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::implementation::{insert_record, AuditKind, InsertRecord};
use super::{AuditTrailError, AuditTrailStore};
use crate::db::{Database, WriteTransaction};

/// Who caused a meeting record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingActor {
    /// The account whose request it was.
    Account(BareJid),
    /// The server's own meeting lifecycle: its sweep, or the provisioning
    /// that follows a stored event.
    LifecycleService,
}

/// What happened to a calendar event or to its dedicated room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingAuditEvent {
    MeetingScheduled,
    MeetingEdited,
    MeetingCancelled,
    MeetingRoomCreated,
    MeetingRoomArchived,
    MeetingRoomRemoved,
}

impl MeetingAuditEvent {
    fn event_type(self) -> &'static str {
        match self {
            Self::MeetingScheduled => "meeting_scheduled",
            Self::MeetingEdited => "meeting_edited",
            Self::MeetingCancelled => "meeting_cancelled",
            Self::MeetingRoomCreated => "meeting_room_created",
            Self::MeetingRoomArchived => "meeting_room_archived",
            Self::MeetingRoomRemoved => "meeting_room_removed",
        }
    }
}

/// One meeting record. `room` is the event's dedicated room when the record
/// is about one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingAuditRecord {
    pub occurred_at_ms: i64,
    pub actor: MeetingActor,
    pub event: MeetingAuditEvent,
    /// The calendar item id of the event.
    pub event_id: String,
    pub room: Option<BareJid>,
}

#[derive(Serialize)]
struct Payload<'a> {
    actor: &'a MeetingActor,
    event_id: &'a str,
}

impl AuditTrailStore {
    /// Append `record` in `tx`, the transaction of the change it records.
    pub fn append_meeting(
        tx: &mut WriteTransaction<'_, '_>,
        record: &MeetingAuditRecord,
    ) -> Result<(), AuditTrailError> {
        let record_id = Uuid::new_v4();
        insert_record(
            tx,
            InsertRecord {
                record_id,
                occurred_at_ms: record.occurred_at_ms,
                kind: AuditKind::Meeting,
                event_type: record.event.event_type(),
                room: record.room.as_ref(),
                space: None,
                call_id: None,
                binding_id: None,
                payload_json: serde_json::to_string(&Payload {
                    actor: &record.actor,
                    event_id: &record.event_id,
                })?,
                correlation_id: record_id.to_string(),
                trace_id: super::current_trace_id(),
            },
        )
    }

    /// Append `record` on its own, for a change that was not made in a
    /// transaction of `db`: a calendar item the PubSub store wrote.
    pub async fn record_meeting(
        db: &Database,
        record: MeetingAuditRecord,
    ) -> Result<(), AuditTrailError> {
        db.write(move |tx| Self::append_meeting(tx, &record)).await
    }
}
