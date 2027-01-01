//! Tenant-local, append-only audit storage. Producers append to the transaction
//! of the durable action they are recording, never to an independent logger.
//! The transaction must be selected by the owning tenant's runtime (the room's
//! tenant, or the 1:1 initiator's tenant), not by an actor's or subject's home.
//! Reading through this module is storage access only; command handlers must
//! enforce the corresponding tenant-owner or space-moderator authorization.
//! Call starts, ends, and participant departures identify the bound SFU by
//! its non-secret durable identity.

mod call_commands;
mod implementation;
mod meetings;
mod participants;
mod reader;
mod settings;
mod waiting_room;

pub(crate) use call_commands::{CallAdmin, OwnerCallCommand, OwnerCallNode};
pub use implementation::{
    current_trace_id, AccountSubject, AuditActor, AuditRecord, AuditResult, AuditService,
    AuditTrailError, AuditTrailStore, CallAuditEvent, CallEndReason, CallParticipant,
    GuestInvitationId, GuestSubject, HostMuteTarget, ModerationActor, ModerationAuditEvent,
    ModerationAuditRecord, ParticipantLeaveReason, RoomOccupant, SfuId,
};
pub use meetings::{MeetingActor, MeetingAuditEvent, MeetingAuditRecord};
pub use participants::{AuthorizedParticipant, ParticipantObservation, ParticipantSnapshot};
pub(crate) use participants::{ResolvedParticipant, PENDING_JOIN_MS};
pub(crate) use reader::{AuditCursor, AuditFilters, CallAuditRow};
pub use settings::CallSettingChangeRecord;
pub(crate) use waiting_room::RoomWaitingLevelChange;

#[cfg(test)]
mod tests;
