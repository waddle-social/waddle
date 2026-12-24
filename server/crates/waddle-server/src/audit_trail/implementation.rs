use jid::{BareJid, FullJid};
use opentelemetry::trace::{TraceContextExt, TraceId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{CallCorrelationId, CallId, CallRoomOwner, MediaAccess, TrackSid};
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::xep::xep0421::OccupantId;

use crate::call_binding::{BindingId, CallBinding};
use crate::db::{Database, DatabaseError, Row, WriteTransaction};

/// The active trace, if this action has one.
pub fn current_trace_id() -> Option<TraceId> {
    let context = tracing::Span::current().context();
    let trace_id = context.span().span_context().trace_id();
    (trace_id != TraceId::INVALID).then_some(trace_id)
}

/// The non-secret durable identity of the SFU that a call is bound to.
/// Key rotation must not change it; replacement by another SFU must.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SfuId(Uuid);

impl SfuId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    /// The SFU a durable call incarnation is bound to.
    pub fn of(binding: &CallBinding) -> Self {
        Self(binding.provider_id.as_uuid())
    }
}

/// Stable guest grant identity; never the invitation token itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GuestInvitationId(Uuid);

impl GuestInvitationId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }
}

/// The XEP-0421 identity remains meaningful after the room session ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomOccupant {
    pub room: BareJid,
    #[serde(with = "occupant_id_serde")]
    pub occupant_id: OccupantId,
}

mod occupant_id_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use waddle_xmpp::xep::xep0421::OccupantId;

    pub(super) fn serialize<S: Serializer>(
        id: &OccupantId,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(id.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OccupantId, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.trim().is_empty() {
            return Err(serde::de::Error::custom("empty occupant id"));
        }
        Ok(OccupantId::new(raw))
    }
}

/// An account and its own tenant, which may differ from the call's tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSubject {
    pub account: BareJid,
    pub tenant: TenantId,
    /// Present for a room participant; absent for a direct-call participant
    /// or an actor (e.g. a tenant owner) outside of the room.
    pub room_occupant: Option<RoomOccupant>,
}

/// A guest is named by their invitation after their temporary identity is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestSubject {
    pub temporary_jid: FullJid,
    pub invitation: GuestInvitationId,
    pub room_occupant: RoomOccupant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallParticipant {
    Member(AccountSubject),
    Visitor(AccountSubject),
    Guest(GuestSubject),
}

impl CallParticipant {
    fn room_occupant(&self) -> Option<&RoomOccupant> {
        match self {
            Self::Member(account) | Self::Visitor(account) => account.room_occupant.as_ref(),
            Self::Guest(guest) => Some(&guest.room_occupant),
        }
    }
}

/// A service acting without a person's identity. Use a concrete actor for
/// owner/operator-initiated actions rather than inferring one from the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditService {
    SfuWebhook,
    SfuReconciliation,
    SfuDrain,
    SignalingCleanup,
    WaitingRoom,
    /// The tenant's manifest or the deployment's configuration, which name
    /// no person.
    TenantConfiguration,
    /// The room's XEP-0045 voice decision, applied to a call in progress.
    /// It names no person: the moderator or configuration change behind it
    /// is not carried to the call.
    RoomVoice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditActor {
    Participant(CallParticipant),
    TenantOwner(AccountSubject),
    DeploymentOperator(Uuid),
    Service(AuditService),
}

impl AuditActor {
    fn room_occupant(&self) -> Option<&RoomOccupant> {
        match self {
            Self::Participant(subject) => subject.room_occupant(),
            Self::TenantOwner(account) => account.room_occupant.as_ref(),
            Self::DeploymentOperator(_) | Self::Service(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditResult {
    Succeeded,
    Refused,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallEndReason {
    LastParticipantLeft,
    TenantOwner,
    DeploymentOperator,
    SfuDrained,
    SfuFailed,
    /// The authorized reservation expired before any media was observed.
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantLeaveReason {
    Left,
    Removed,
    RemovedByModeration,
    RemovedStaleAuthorization,
    RemovedDisplacedDevice,
}

/// The participant and audio publications named by a mute intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMuteTarget {
    pub subject: CallParticipant,
    pub tracks: Vec<TrackSid>,
}

/// Typed call audit payload with no call content, caption text, or media statistics.
/// Starts, ends, and participant departures name the durable SFU identity;
/// participant joins do not carry a separate SFU field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum CallAuditEvent {
    Started {
        actor: AuditActor,
        sfu: SfuId,
        result: AuditResult,
    },
    Ended {
        actor: AuditActor,
        sfu: SfuId,
        reason: CallEndReason,
        result: AuditResult,
    },
    /// `media_access` is what the participant was admitted with: a viewer
    /// could not publish media when they joined. Every join written since
    /// tenant schema v17 has it; `None` is a record from before, when the
    /// trail did not say.
    ParticipantJoined {
        actor: AuditActor,
        subject: CallParticipant,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_access: Option<MediaAccess>,
        result: AuditResult,
    },
    /// A participant in the call gained or lost the right to publish media;
    /// `media_access` is the new value, confirmed on the SFU.
    ParticipantMediaAccessChanged {
        actor: AuditActor,
        subject: CallParticipant,
        media_access: MediaAccess,
        result: AuditResult,
    },
    ParticipantLeft {
        actor: AuditActor,
        subject: CallParticipant,
        sfu: SfuId,
        reason: ParticipantLeaveReason,
        result: AuditResult,
    },
    /// The lock decision and reconnect snapshot commit with the audit event.
    HostLock {
        actor: AuditActor,
        sfu: SfuId,
    },
    HostUnlock {
        actor: AuditActor,
        sfu: SfuId,
    },
    /// A moderator raised the waiting-room level of this call above the one
    /// in force, `from`. It commits with the raise.
    HostRaiseWaitingRoom {
        actor: AuditActor,
        sfu: SfuId,
        from: WaitingRoomLevel,
        to: WaitingRoomLevel,
    },
    Knock {
        actor: AuditActor,
    },
    KnockAdmitted {
        actor: AuditActor,
        subject: CallParticipant,
    },
    KnockDenied {
        actor: AuditActor,
        subject: CallParticipant,
    },
    KnockExpired {
        actor: AuditActor,
        subject: CallParticipant,
    },
    KnockWithdrawn {
        actor: AuditActor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<CallParticipant>,
    },
    /// The durable removal decision and its provider ejections commit together.
    HostRemove {
        actor: AuditActor,
        sfu: SfuId,
        subject: CallParticipant,
    },
    /// Recorded before the provider requests. This is an intent, not a result.
    HostMuteAll {
        actor: AuditActor,
        sfu: SfuId,
        targets: Vec<HostMuteTarget>,
    },
}

impl CallAuditEvent {
    fn event_type(&self) -> &'static str {
        match self {
            Self::Started { .. } => "call_started",
            Self::Ended { .. } => "call_ended",
            Self::ParticipantJoined { .. } => "participant_joined",
            Self::ParticipantMediaAccessChanged { .. } => "participant_media_access_changed",
            Self::ParticipantLeft { .. } => "participant_left",
            Self::HostLock { .. } => "host_lock",
            Self::HostUnlock { .. } => "host_unlock",
            Self::HostRaiseWaitingRoom { .. } => "host_raise_waiting_room",
            Self::Knock { .. } => "knock",
            Self::KnockAdmitted { .. } => "knock_admitted",
            Self::KnockDenied { .. } => "knock_denied",
            Self::KnockExpired { .. } => "knock_expired",
            Self::KnockWithdrawn { .. } => "knock_withdrawn",
            Self::HostRemove { .. } => "host_remove",
            Self::HostMuteAll { .. } => "host_mute_all",
        }
    }

    fn actor(&self) -> &AuditActor {
        match self {
            Self::Started { actor, .. }
            | Self::Ended { actor, .. }
            | Self::ParticipantJoined { actor, .. }
            | Self::ParticipantMediaAccessChanged { actor, .. }
            | Self::ParticipantLeft { actor, .. }
            | Self::HostLock { actor, .. }
            | Self::HostUnlock { actor, .. }
            | Self::HostRaiseWaitingRoom { actor, .. }
            | Self::Knock { actor }
            | Self::KnockAdmitted { actor, .. }
            | Self::KnockDenied { actor, .. }
            | Self::KnockExpired { actor, .. }
            | Self::KnockWithdrawn { actor, .. }
            | Self::HostRemove { actor, .. }
            | Self::HostMuteAll { actor, .. } => actor,
        }
    }

    fn sfu(&self) -> Option<SfuId> {
        match self {
            Self::Started { sfu, .. }
            | Self::Ended { sfu, .. }
            | Self::ParticipantLeft { sfu, .. }
            | Self::HostLock { sfu, .. }
            | Self::HostUnlock { sfu, .. }
            | Self::HostRaiseWaitingRoom { sfu, .. }
            | Self::HostRemove { sfu, .. }
            | Self::HostMuteAll { sfu, .. } => Some(*sfu),
            Self::ParticipantJoined { .. }
            | Self::ParticipantMediaAccessChanged { .. }
            | Self::Knock { .. }
            | Self::KnockAdmitted { .. }
            | Self::KnockDenied { .. }
            | Self::KnockExpired { .. }
            | Self::KnockWithdrawn { .. } => None,
        }
    }

    fn subjects(&self) -> impl Iterator<Item = &CallParticipant> {
        let (subject, targets) = match self {
            Self::HostRemove { subject, .. }
            | Self::ParticipantJoined { subject, .. }
            | Self::ParticipantMediaAccessChanged { subject, .. }
            | Self::ParticipantLeft { subject, .. }
            | Self::KnockAdmitted { subject, .. }
            | Self::KnockDenied { subject, .. }
            | Self::KnockExpired { subject, .. } => (Some(subject), &[][..]),
            Self::HostMuteAll { targets, .. } => (None, targets.as_slice()),
            Self::Started { .. }
            | Self::Ended { .. }
            | Self::HostLock { .. }
            | Self::HostUnlock { .. }
            | Self::HostRaiseWaitingRoom { .. }
            | Self::Knock { .. } => (None, &[][..]),
            Self::KnockWithdrawn { subject, .. } => (subject.as_ref(), &[][..]),
        };
        subject
            .into_iter()
            .chain(targets.iter().map(|target| &target.subject))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuditTrailError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Payload(#[from] serde_json::Error),
    #[error("audit record has invalid or inconsistent fields")]
    InvalidRecord,
}

/// A call record's routing and correlation can only be derived from its typed
/// call ID. Direct calls have no room JID; MUC calls have their room's JID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    record_id: Uuid,
    occurred_at_ms: i64,
    call_id: CallId,
    binding_id: Option<BindingId>,
    room: Option<BareJid>,
    correlation_id: CallCorrelationId,
    trace_id: Option<TraceId>,
    event: CallAuditEvent,
}

impl AuditRecord {
    /// Create once per action (retain the record ID across retry of that
    /// action); a duplicate ID is rejected, never overwritten.
    pub fn new_call(
        occurred_at_ms: i64,
        call_id: CallId,
        trace_id: Option<TraceId>,
        event: CallAuditEvent,
    ) -> Result<Self, AuditTrailError> {
        Self::for_action(Uuid::new_v4(), occurred_at_ms, call_id, trace_id, event)
    }

    /// Create a lifecycle record naming the durable call incarnation, not
    /// only its reusable call ID. An event naming an SFU must match the
    /// binding's provider. The transaction's transition CAS prevents an
    /// accepted action from being recorded twice.
    pub fn for_binding(
        occurred_at_ms: i64,
        binding: &CallBinding,
        trace_id: Option<TraceId>,
        event: CallAuditEvent,
    ) -> Result<Self, AuditTrailError> {
        if event.sfu().is_some_and(|sfu| sfu != SfuId::of(binding)) {
            return Err(AuditTrailError::InvalidRecord);
        }
        let mut record = Self::new_call(occurred_at_ms, binding.call_id.clone(), trace_id, event)?;
        record.binding_id = Some(binding.id);
        Ok(record)
    }

    /// Build the record for a known durable action ID. A producer replaying
    /// an action can reuse its persisted ID rather than minting a second one.
    pub fn for_action(
        record_id: Uuid,
        occurred_at_ms: i64,
        call_id: CallId,
        trace_id: Option<TraceId>,
        event: CallAuditEvent,
    ) -> Result<Self, AuditTrailError> {
        let room =
            match CallRoomOwner::parse(call_id.as_str()).ok_or(AuditTrailError::InvalidRecord)? {
                CallRoomOwner::MucRoom(room) => Some(room),
                CallRoomOwner::Initiator(_) => None,
            };
        // A room participant is never described using only their account:
        // retain the room identity even after presence or a guest grant is gone.
        if room.is_some()
            && (matches!(event.actor(), AuditActor::Participant(p) if p.room_occupant().is_none())
                || event.subjects().any(|p| p.room_occupant().is_none()))
        {
            return Err(AuditTrailError::InvalidRecord);
        }
        for occupant in event
            .actor()
            .room_occupant()
            .into_iter()
            .chain(event.subjects().filter_map(CallParticipant::room_occupant))
        {
            if Some(&occupant.room) != room.as_ref()
                || occupant.occupant_id.as_str().trim().is_empty()
            {
                return Err(AuditTrailError::InvalidRecord);
            }
        }
        let correlation_id = CallCorrelationId::for_call(&call_id);
        Ok(Self {
            record_id,
            occurred_at_ms,
            call_id,
            binding_id: None,
            room,
            correlation_id,
            trace_id: trace_id.filter(|id| *id != TraceId::INVALID),
            event,
        })
    }

    pub fn record_id(&self) -> Uuid {
        self.record_id
    }
    pub fn occurred_at_ms(&self) -> i64 {
        self.occurred_at_ms
    }
    pub fn call_id(&self) -> &CallId {
        &self.call_id
    }
    pub fn binding_id(&self) -> Option<BindingId> {
        self.binding_id
    }
    pub fn room(&self) -> Option<&BareJid> {
        self.room.as_ref()
    }
    pub fn correlation_id(&self) -> &CallCorrelationId {
        &self.correlation_id
    }
    pub fn trace_id(&self) -> Option<TraceId> {
        self.trace_id
    }
    pub fn event(&self) -> &CallAuditEvent {
        &self.event
    }
}

/// Extension contract for #2036: each typed moderation payload defines its
/// own event discriminant. No generic JSON input is accepted by the store.
/// Define a closed enum of moderation variants implementing this trait when
/// that feature lands; the shared table and append protocol stay unchanged.
pub trait ModerationAuditEvent: Serialize + DeserializeOwned {
    fn event_type(&self) -> &'static str;
}

/// Moderation can be initiated by an ordinary account or by the tenant's
/// automatic moderation service; neither is necessarily a call participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationActor {
    Account(AccountSubject),
    Automod,
}

impl ModerationActor {
    fn room_occupant(&self) -> Option<&RoomOccupant> {
        match self {
            Self::Account(account) => account.room_occupant.as_ref(),
            Self::Automod => None,
        }
    }
}

/// A moderation trail uses the same storage and retention as the call trail.
/// It is scoped to the canonical projected Space JID so a reader authorized
/// for that space cannot select another space's moderation events. Room is
/// optional, for example when reporting a direct message in a shared space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModerationAuditRecord<E> {
    pub record_id: Uuid,
    pub occurred_at_ms: i64,
    pub space: BareJid,
    pub room: Option<BareJid>,
    pub correlation_id: Uuid,
    pub trace_id: Option<TraceId>,
    pub actor: ModerationActor,
    /// Some actions (such as settings changes) concern the space itself.
    pub subject: Option<AccountSubject>,
    pub result: AuditResult,
    pub event: E,
}

#[derive(Serialize)]
struct ModerationPayloadRef<'a, E> {
    actor: &'a ModerationActor,
    subject: Option<&'a AccountSubject>,
    result: AuditResult,
    event: &'a E,
}

#[derive(Deserialize)]
struct ModerationPayload<E> {
    actor: ModerationActor,
    subject: Option<AccountSubject>,
    result: AuditResult,
    event: E,
}

/// Storage handle for one tenant database. The transaction-only append API
/// is an associated function by design: a caller cannot accidentally append
/// through a different store handle than their action's transaction.
#[derive(Clone)]
pub struct AuditTrailStore {
    pub(super) db: Database,
}

impl AuditTrailStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub fn append(
        tx: &mut WriteTransaction<'_, '_>,
        record: &AuditRecord,
    ) -> Result<(), AuditTrailError> {
        insert_record(
            tx,
            InsertRecord {
                record_id: record.record_id,
                occurred_at_ms: record.occurred_at_ms,
                kind: AuditKind::Call,
                event_type: record.event.event_type(),
                room: record.room(),
                space: None,
                call_id: Some(record.call_id()),
                binding_id: record.binding_id(),
                payload_json: serde_json::to_string(&record.event)?,
                correlation_id: record.correlation_id.as_str().to_owned(),
                trace_id: record.trace_id,
            },
        )
    }

    pub fn append_moderation<E: ModerationAuditEvent>(
        tx: &mut WriteTransaction<'_, '_>,
        record: &ModerationAuditRecord<E>,
    ) -> Result<(), AuditTrailError> {
        validate_moderation_scope(
            &record.space,
            record.room.as_ref(),
            &record.actor,
            record.subject.as_ref(),
        )?;
        let payload = ModerationPayloadRef {
            actor: &record.actor,
            subject: record.subject.as_ref(),
            result: record.result,
            event: &record.event,
        };
        insert_record(
            tx,
            InsertRecord {
                record_id: record.record_id,
                occurred_at_ms: record.occurred_at_ms,
                kind: AuditKind::Moderation,
                event_type: record.event.event_type(),
                room: record.room.as_ref(),
                space: Some(&record.space),
                call_id: None,
                binding_id: None,
                payload_json: serde_json::to_string(&payload)?,
                correlation_id: record.correlation_id.to_string(),
                trace_id: record.trace_id.filter(|id| *id != TraceId::INVALID),
            },
        )
    }

    /// Read call starts, ends, joins, departures and media access changes.
    /// The caller must be authorized.
    pub async fn read_call_lifecycle(
        &self,
        limit: u32,
    ) -> Result<Vec<AuditRecord>, AuditTrailError> {
        self.read_call_records(
            "SELECT record_id, occurred_at_ms, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id \
             FROM audit_records WHERE kind = 'call' AND event_type IN ('call_started', 'call_ended', 'participant_joined', 'participant_left', 'participant_media_access_changed') \
             ORDER BY occurred_at_ms DESC, record_id DESC LIMIT ?",
            limit,
        )
        .await
    }

    /// Read host mute intent records. The caller must be authorized.
    pub async fn read_host_mute_all(
        &self,
        limit: u32,
    ) -> Result<Vec<AuditRecord>, AuditTrailError> {
        self.read_call_records(
            "SELECT record_id, occurred_at_ms, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id \
             FROM audit_records WHERE kind = 'call' AND event_type = 'host_mute_all' \
             ORDER BY occurred_at_ms DESC, record_id DESC LIMIT ?",
            limit,
        )
        .await
    }

    async fn read_call_records(
        &self,
        sql: &str,
        limit: u32,
    ) -> Result<Vec<AuditRecord>, AuditTrailError> {
        let conn = self.db.guard().await?;
        let mut rows = conn
            .query(sql, crate::db_params![i64::from(limit.min(MAX_READ_PAGE))])
            .await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(decode_call(&row)?);
        }
        Ok(records)
    }

    /// Caller must already be authorized to read this space's moderation trail.
    pub async fn read_moderation<E: ModerationAuditEvent>(
        &self,
        space: &BareJid,
        limit: u32,
    ) -> Result<Vec<ModerationAuditRecord<E>>, AuditTrailError> {
        let conn = self.db.guard().await?;
        let mut rows = conn.query(
            "SELECT record_id, occurred_at_ms, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id \
             FROM audit_records WHERE kind = 'moderation' AND space_jid = ? ORDER BY occurred_at_ms DESC, record_id DESC LIMIT ?",
            crate::db_params![space.to_string(), i64::from(limit.min(MAX_READ_PAGE))],
        ).await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(decode_moderation(&row, space)?);
        }
        Ok(records)
    }

    /// Delete a single bounded batch. Both kinds use the same cutoff and
    /// records exactly at the cutoff are retained. Return the connection to
    /// the database before the retention worker decides whether to continue.
    pub(crate) async fn prune_batch_before(
        &self,
        cutoff_ms: i64,
        max_rows: u32,
    ) -> Result<u64, AuditTrailError> {
        let conn = self.db.guard().await?;
        Ok(conn
            .execute(
                "DELETE FROM audit_records WHERE record_id IN (\
                SELECT record_id FROM audit_records WHERE occurred_at_ms < ? \
                ORDER BY occurred_at_ms, record_id LIMIT ?)",
                crate::db_params![cutoff_ms, i64::from(max_rows)],
            )
            .await?)
    }
}

pub(super) const MAX_READ_PAGE: u32 = 1000;

#[derive(Debug, Clone, Copy)]
pub(super) enum AuditKind {
    Call,
    Moderation,
    Meeting,
}

impl AuditKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Moderation => "moderation",
            Self::Meeting => "meeting",
        }
    }
}

/// SQL-encoded record fields never escape the persistence boundary.
pub(super) struct InsertRecord<'a> {
    pub(super) record_id: Uuid,
    pub(super) occurred_at_ms: i64,
    pub(super) kind: AuditKind,
    pub(super) event_type: &'static str,
    pub(super) room: Option<&'a BareJid>,
    pub(super) space: Option<&'a BareJid>,
    pub(super) call_id: Option<&'a CallId>,
    pub(super) binding_id: Option<BindingId>,
    pub(super) payload_json: String,
    pub(super) correlation_id: String,
    pub(super) trace_id: Option<TraceId>,
}

pub(super) fn insert_record(
    tx: &mut WriteTransaction<'_, '_>,
    record: InsertRecord<'_>,
) -> Result<(), AuditTrailError> {
    if record.event_type.trim().is_empty() {
        return Err(AuditTrailError::InvalidRecord);
    }
    tx.execute(
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        crate::db_params![record.record_id.to_string(), record.occurred_at_ms, record.kind.as_str(), record.event_type,
            record.room.map(ToString::to_string), record.space.map(ToString::to_string), record.call_id.map(CallId::as_str), record.payload_json,
            record.correlation_id, record.trace_id.map(|id| id.to_string()), record.binding_id.map(|id| id.to_string())],
    )?;
    Ok(())
}

pub(super) fn decode_uuid(text: &str) -> Result<Uuid, AuditTrailError> {
    Uuid::parse_str(text).map_err(|_| AuditTrailError::InvalidRecord)
}

fn decode_trace(row: &Row) -> Result<Option<TraceId>, AuditTrailError> {
    row.get::<Option<String>>(8)?
        .map(|value| {
            let id = TraceId::from_hex(&value).map_err(|_| AuditTrailError::InvalidRecord)?;
            if id == TraceId::INVALID || id.to_string() != value {
                return Err(AuditTrailError::InvalidRecord);
            }
            Ok(id)
        })
        .transpose()
}

fn decode_call(row: &Row) -> Result<AuditRecord, AuditTrailError> {
    let call_id = row
        .get::<Option<String>>(5)?
        .ok_or(AuditTrailError::InvalidRecord)?;
    let event: CallAuditEvent = serde_json::from_str(&row.get::<String>(6)?)?;
    let mut record = AuditRecord::for_action(
        decode_uuid(&row.get::<String>(0)?)?,
        row.get(1)?,
        CallId::try_new(call_id).map_err(|_| AuditTrailError::InvalidRecord)?,
        decode_trace(row)?,
        event,
    )?;
    record.binding_id = row
        .get::<Option<String>>(9)?
        .map(|id| decode_uuid(&id).map(BindingId::from_uuid))
        .transpose()?;
    if row.get::<String>(2)? != record.event.event_type()
        || row.get::<Option<String>>(3)? != record.room().map(ToString::to_string)
        || row.get::<Option<String>>(4)?.is_some()
        || row.get::<String>(7)? != record.correlation_id.as_str()
    {
        return Err(AuditTrailError::InvalidRecord);
    }
    Ok(record)
}

fn validate_moderation_scope(
    space: &BareJid,
    room: Option<&BareJid>,
    actor: &ModerationActor,
    subject: Option<&AccountSubject>,
) -> Result<(), AuditTrailError> {
    if space.node().is_none() || room.is_some_and(|jid| jid.node().is_none()) {
        return Err(AuditTrailError::InvalidRecord);
    }
    for occupant in actor
        .room_occupant()
        .into_iter()
        .chain(subject.and_then(|account| account.room_occupant.as_ref()))
    {
        if Some(&occupant.room) != room || occupant.occupant_id.as_str().trim().is_empty() {
            return Err(AuditTrailError::InvalidRecord);
        }
    }
    Ok(())
}

fn decode_moderation<E: ModerationAuditEvent>(
    row: &Row,
    space: &BareJid,
) -> Result<ModerationAuditRecord<E>, AuditTrailError> {
    let payload: ModerationPayload<E> = serde_json::from_str(&row.get::<String>(6)?)?;
    if row.get::<String>(2)? != payload.event.event_type()
        || row.get::<Option<String>>(4)?.as_deref() != Some(space.as_str())
        || row.get::<Option<String>>(5)?.is_some()
        || row.get::<Option<String>>(9)?.is_some()
    {
        return Err(AuditTrailError::InvalidRecord);
    }
    let room = row
        .get::<Option<String>>(3)?
        .map(|value| {
            value
                .parse::<BareJid>()
                .map_err(|_| AuditTrailError::InvalidRecord)
        })
        .transpose()?;
    validate_moderation_scope(
        space,
        room.as_ref(),
        &payload.actor,
        payload.subject.as_ref(),
    )?;
    Ok(ModerationAuditRecord {
        record_id: decode_uuid(&row.get::<String>(0)?)?,
        occurred_at_ms: row.get(1)?,
        space: space.clone(),
        room,
        correlation_id: decode_uuid(&row.get::<String>(7)?)?,
        trace_id: decode_trace(row)?,
        actor: payload.actor,
        subject: payload.subject,
        result: payload.result,
        event: payload.event,
    })
}
