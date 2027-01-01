//! Durable accepted media observations, scoped to one call binding.
//! Admission is not a join: it records the subject assigned before a
//! token is published. Only an authenticated provider observation of that
//! exact binding, generation and SID can turn it into a joined participant.

use jid::FullJid;
use opentelemetry::trace::TraceId;
use uuid::Uuid;
use waddle_sfu::{Identity, MediaAccess, ObservedCallSids, ParticipantSid, RoomOccupancy, RoomSid};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::{
    current_trace_id, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailError,
    AuditTrailStore, CallAuditEvent, CallParticipant, ParticipantLeaveReason, SfuId,
};
use crate::call_binding::{BindingId, CallBinding};
use crate::call_teardown_outbox::CallTeardownIntentId;
use crate::db::{Row, Transaction, WriteTransaction};

/// Subject and exact identity authorized by signaling, never supplied by the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedParticipant {
    pub identity: Identity,
    pub generation: Option<OccupancySessionGeneration>,
    pub subject: CallParticipant,
    /// What the token released for this admission lets the participant do.
    pub media_access: MediaAccess,
}

/// A subject resolved from signaling before any credential says what it may
/// do. Only the publication that mints the credential knows that, so only
/// it turns this into an admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedParticipant {
    pub(crate) identity: Identity,
    pub(crate) generation: Option<OccupancySessionGeneration>,
    pub(crate) subject: CallParticipant,
}

impl ResolvedParticipant {
    pub(crate) fn admit(self, media_access: MediaAccess) -> AuthorizedParticipant {
        AuthorizedParticipant {
            identity: self.identity,
            generation: self.generation,
            subject: self.subject,
            media_access,
        }
    }
}

/// Distinguish accepted observations from retransmissions, stale evidence and
/// observations which lack a previously authorized typed subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticipantObservation {
    Applied,
    /// The exact historical media departure was durably accepted, but a
    /// newer admitted generation owns signaling projection and cleanup.
    HistoricalDeparture,
    Duplicate,
    /// The exact current authorized identity has an unseen provider SID,
    /// but the receipt's timestamp cannot order it against durable evidence.
    /// A join receipt is retained pending exact matching departure or
    /// definitive provider evidence; it is not yet an accepted join.
    Ambiguous,
    Stale,
    MissingAdmission,
}

struct Evidence<'a> {
    room: &'a RoomSid,
    participant: &'a ParticipantSid,
    generation: Option<OccupancySessionGeneration>,
    event_at_ms: Option<i64>,
}

impl<'a> Evidence<'a> {
    fn from_observation(binding: &CallBinding, observed: &'a ObservedCallSids) -> Option<Self> {
        (observed.binding_id == Some(binding.id)).then_some(())?;
        Some(Self {
            room: observed.room_sid.as_ref()?,
            participant: observed.participant_sid.as_ref()?,
            generation: observed.media_generation,
            event_at_ms: observed
                .observed_event_at
                .map(|time| time.timestamp_millis()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParticipantState {
    identity: Identity,
    generation: Option<OccupancySessionGeneration>,
    room: RoomSid,
    participant: ParticipantSid,
    event_at_ms: Option<i64>,
    accepted_at_ms: i64,
    departed: bool,
    subject: CallParticipant,
    media_access: MediaAccess,
    removal_intent_id: Option<CallTeardownIntentId>,
    removal_reason: Option<ParticipantLeaveReason>,
    removal_operation_token: Option<Uuid>,
    pending: Option<PendingJoin>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingJoin {
    actor: AuditActor,
    trace_id: Option<TraceId>,
}

fn removal_reason_code(reason: ParticipantLeaveReason) -> &'static str {
    match reason {
        ParticipantLeaveReason::Left => "left",
        ParticipantLeaveReason::Removed => "removed",
        ParticipantLeaveReason::RemovedByModeration => "removed_by_moderation",
        ParticipantLeaveReason::RemovedStaleAuthorization => "removed_stale_authorization",
        ParticipantLeaveReason::RemovedDisplacedDevice => "removed_displaced_device",
    }
}

fn decode_removal_reason(value: &str) -> Result<ParticipantLeaveReason, AuditTrailError> {
    match value {
        "removed" => Ok(ParticipantLeaveReason::Removed),
        "removed_by_moderation" => Ok(ParticipantLeaveReason::RemovedByModeration),
        "removed_stale_authorization" => Ok(ParticipantLeaveReason::RemovedStaleAuthorization),
        "removed_displaced_device" => Ok(ParticipantLeaveReason::RemovedDisplacedDevice),
        _ => Err(AuditTrailError::InvalidRecord),
    }
}

fn generation_key(generation: Option<OccupancySessionGeneration>) -> String {
    generation
        .map(|generation| generation.to_string())
        .unwrap_or_default()
}

fn decode_participant(row: &Row) -> Result<ParticipantState, AuditTrailError> {
    let removal_intent_id = row
        .get::<Option<String>>(8)?
        .map(CallTeardownIntentId::from_stored);
    let removal_reason = row
        .get::<Option<String>>(9)?
        .as_deref()
        .map(decode_removal_reason)
        .transpose()?;
    let removal_operation_token = row
        .get::<Option<String>>(13)?
        .map(|value| {
            value
                .parse::<Uuid>()
                .map_err(|_| AuditTrailError::InvalidRecord)
        })
        .transpose()?;
    if removal_intent_id.is_some() != removal_reason.is_some()
        || removal_intent_id.is_some() != removal_operation_token.is_some()
    {
        return Err(AuditTrailError::InvalidRecord);
    }
    let pending_actor = row.get::<Option<String>>(11)?;
    let pending_trace = row.get::<Option<String>>(12)?;
    let pending = match (row.get::<i64>(10)?, pending_actor) {
        (0, None) if pending_trace.is_none() => None,
        (1, Some(actor)) => Some(PendingJoin {
            actor: serde_json::from_str(&actor)?,
            trace_id: pending_trace
                .map(|value| {
                    let trace_id =
                        TraceId::from_hex(&value).map_err(|_| AuditTrailError::InvalidRecord)?;
                    if trace_id == TraceId::INVALID || trace_id.to_string() != value {
                        return Err(AuditTrailError::InvalidRecord);
                    }
                    Ok(trace_id)
                })
                .transpose()?,
        }),
        _ => return Err(AuditTrailError::InvalidRecord),
    };
    Ok(ParticipantState {
        generation: decode_generation(row.get::<String>(0)?)?,
        room: RoomSid::try_new(row.get::<String>(1)?)
            .map_err(|_| AuditTrailError::InvalidRecord)?,
        participant: ParticipantSid::try_new(row.get::<String>(2)?)
            .map_err(|_| AuditTrailError::InvalidRecord)?,
        event_at_ms: row.get(3)?,
        accepted_at_ms: row.get(4)?,
        departed: row.get::<i64>(5)? != 0,
        subject: serde_json::from_str(&row.get::<String>(6)?)?,
        media_access: decode_media_access(&row.get::<String>(14)?)?,
        identity: decode_identity(row.get::<String>(7)?)?,
        removal_intent_id,
        removal_reason,
        removal_operation_token,
        pending,
    })
}

fn decode_media_access(value: &str) -> Result<MediaAccess, AuditTrailError> {
    MediaAccess::ALL
        .into_iter()
        .find(|access| access.as_str() == value)
        .ok_or(AuditTrailError::InvalidRecord)
}

fn decode_generation(value: String) -> Result<Option<OccupancySessionGeneration>, AuditTrailError> {
    if value.is_empty() {
        Ok(None)
    } else {
        value
            .parse()
            .map(Some)
            .map_err(|_| AuditTrailError::InvalidRecord)
    }
}

fn decode_identity(value: String) -> Result<Identity, AuditTrailError> {
    value
        .parse()
        .map(Identity::from_jid)
        .map_err(|_| AuditTrailError::InvalidRecord)
}

/// Durable observation and admission state captured before a provider probe.
/// Its opaque equality check prevents applying an in-flight media snapshot
/// to newly admitted, departed, replaced or explicitly targeted participants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParticipantSnapshot {
    binding_id: BindingId,
    participants: Vec<ParticipantState>,
    admissions: Vec<AdmissionState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AdmissionState {
    identity: Identity,
    generation: Option<OccupancySessionGeneration>,
    subject: CallParticipant,
    media_access: MediaAccess,
    revision: i64,
}

impl ParticipantSnapshot {
    /// A migrated pre-audit binding may not yet have any subject evidence.
    pub fn has_admissions(&self) -> bool {
        !self.admissions.is_empty()
    }

    /// Whether signaling has ever authorized this exact identity on the
    /// binding. An untracked legacy identity must not be mistaken for a
    /// tracked participant whose provider evidence was ambiguous.
    pub fn has_admission_for(&self, identity: &Identity) -> bool {
        self.admissions
            .iter()
            .any(|admission| &admission.identity == identity)
    }

    /// Whether the provider reported this exact identity joined to the
    /// binding's media and not yet departed.
    pub fn is_in_call(&self, identity: &Identity) -> bool {
        self.participants.iter().any(|participant| {
            &participant.identity == identity
                && !participant.departed
                && participant.pending.is_none()
        })
    }

    /// Whether the provider ever reported this exact identity joined to the
    /// binding's media. An identity a superseding invite replaced before it
    /// answered never did.
    pub fn has_joined(&self, identity: &Identity) -> bool {
        self.participants
            .iter()
            .any(|participant| &participant.identity == identity && participant.pending.is_none())
    }
}

const ACTIVE_BINDING_SQL: &str =
    "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND call_id=? AND provider_id=? \
     AND ended_at_ms IS NULL AND (?=1 OR termination_requested_at_ms IS NULL)";

fn active_binding_params(binding: &CallBinding, allow_drain: bool) -> Vec<crate::db::Value> {
    crate::db_params![
        binding.id.to_string(),
        binding.call_id.as_str(),
        binding.provider_id.to_string(),
        i64::from(allow_drain)
    ]
}

/// Verify the durable row rather than relying on a binding snapshot from a
/// caller that might predate drain, terminalization or a different call.
fn active_binding(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    allow_drain: bool,
) -> Result<bool, AuditTrailError> {
    Ok(tx
        .query(
            ACTIVE_BINDING_SQL,
            active_binding_params(binding, allow_drain),
        )?
        .next_row()
        .is_some())
}

/// How long an admitted participant who has not joined keeps a seat, and a
/// call nobody has joined its room slot: the grace the SFU registry gives a
/// registered participant to appear.
pub(crate) const PENDING_JOIN_MS: i64 = waddle_sfu::RECONCILE_GRACE_SECONDS * 1000;

/// Accepted joins hold a seat until they depart. A join receipt that could
/// not be ordered, and an admission with no observation of its own
/// generation since, hold one only for the pending window: neither is proof
/// that the participant is in the room.
const SEATS_TAKEN_SQL: &str =
    "SELECT identity FROM call_audit_participants WHERE binding_id=? AND departed=0 \
     AND (pending_join=0 OR accepted_at_ms > ?) \
     UNION SELECT admission.identity FROM call_audit_admissions AS admission \
     WHERE admission.binding_id=? AND admission.admission_revision > ? AND NOT EXISTS (\
     SELECT 1 FROM call_audit_participants AS seen WHERE seen.binding_id=admission.binding_id \
     AND seen.identity=admission.identity AND seen.generation=admission.generation \
     AND seen.accepted_at_ms >= admission.admission_revision)";

const ADMISSION_INSERT_SQL: &str = "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision, media_access) VALUES (?, ?, ?, ?, ?, ?) \
     ON CONFLICT(binding_id, identity, generation) DO UPDATE SET admission_revision=excluded.admission_revision, media_access=excluded.media_access \
     WHERE subject_json=excluded.subject_json AND admission_revision <= excluded.admission_revision";

/// A refresh of the same generation keeps the stored media access while that
/// identity has media in the call, unordered receipts included: from the
/// join on, only a confirmed grant ([`AuditTrailStore::record_media_access`])
/// may change it, so a refresh racing a voice change can neither hide the
/// change nor put an older value back.
const ADMISSION_REFRESH_IN_CALL_SQL: &str = "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision, media_access) VALUES (?, ?, ?, ?, ?, ?) \
     ON CONFLICT(binding_id, identity, generation) DO UPDATE SET admission_revision=excluded.admission_revision \
     WHERE subject_json=excluded.subject_json AND admission_revision <= excluded.admission_revision";

fn has_media_in_call(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
) -> Result<bool, AuditTrailError> {
    Ok(tx
        .query(
            "SELECT 1 FROM call_audit_participants WHERE binding_id=? AND identity=? AND departed=0 LIMIT 1",
            crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
        )?
        .next_row()
        .is_some())
}

fn admission_identity_matches(admission: &AuthorizedParticipant) -> bool {
    match &admission.subject {
        CallParticipant::Member(account) | CallParticipant::Visitor(account) => {
            admission.identity.as_jid().to_bare() == account.account
        }
        CallParticipant::Guest(guest) => admission.identity.as_jid() == &guest.temporary_jid,
    }
}

/// Validate the subject against the call's typed room/initiator scope using
/// the same contract as the eventual append, then bind its row.
fn admission_params(
    binding: &CallBinding,
    admission: &AuthorizedParticipant,
) -> Result<Vec<crate::db::Value>, AuditTrailError> {
    AuditRecord::for_binding(
        binding.last_admitted_at_ms,
        binding,
        None,
        CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Participant(admission.subject.clone()),
            subject: admission.subject.clone(),
            media_access: Some(admission.media_access),
            result: AuditResult::Succeeded,
        },
    )?;
    Ok(crate::db_params![
        binding.id.to_string(),
        admission.identity.as_jid().as_str(),
        generation_key(admission.generation),
        serde_json::to_string(&admission.subject)?,
        binding.last_admitted_at_ms,
        admission.media_access.as_str()
    ])
}

enum SubjectResolution {
    Current(CallParticipant, MediaAccess),
    Superseded,
    Untracked,
}

impl AuditTrailStore {
    /// Admission supplied the authenticated account or guest invitation.
    /// Never infer either from a provider's participant attributes.
    pub(crate) fn admitted_subject(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
    ) -> Result<Option<CallParticipant>, AuditTrailError> {
        let Some(row) = latest_admission(tx, binding, identity)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&row.get::<String>(1)?)?))
    }
}

fn latest_admission(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
) -> Result<Option<Row>, AuditTrailError> {
    let mut rows = tx.query(
        "SELECT generation, subject_json, media_access FROM call_audit_admissions \
         WHERE binding_id=? AND identity=? ORDER BY admission_revision DESC LIMIT 1",
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
    )?;
    Ok(rows.next_row())
}

fn current_subject(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
) -> Result<SubjectResolution, AuditTrailError> {
    let Some(row) = latest_admission(tx, binding, identity)? else {
        return Ok(SubjectResolution::Untracked);
    };
    if row.get::<String>(0)? != generation_key(evidence.generation) {
        return Ok(SubjectResolution::Superseded);
    }
    Ok(SubjectResolution::Current(
        serde_json::from_str(&row.get::<String>(1)?)?,
        decode_media_access(&row.get::<String>(2)?)?,
    ))
}

const PARTICIPANT_SELECT: &str = "SELECT participant.generation, participant.room_sid, participant.participant_sid, participant.event_at_ms, participant.accepted_at_ms, participant.departed, admission.subject_json, participant.identity, participant.removal_intent_id, participant.removal_reason, participant.pending_join, participant.pending_actor_json, participant.pending_trace_id, participant.removal_operation_token, participant.media_access \
    FROM call_audit_participants AS participant JOIN call_audit_admissions AS admission \
    ON participant.binding_id=admission.binding_id AND participant.identity=admission.identity AND participant.generation=admission.generation";

const SNAPSHOT_PARTICIPANTS_ORDER: &str =
    " WHERE participant.binding_id=? ORDER BY participant.identity, participant.room_sid, participant.participant_sid";

static SNAPSHOT_PARTICIPANTS_SQL: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{PARTICIPANT_SELECT}{SNAPSHOT_PARTICIPANTS_ORDER}"));

const SNAPSHOT_ADMISSIONS_SQL: &str = "SELECT identity, generation, subject_json, admission_revision, media_access FROM call_audit_admissions WHERE binding_id=? ORDER BY identity, generation";

fn snapshot_params(binding: &CallBinding) -> Vec<crate::db::Value> {
    crate::db_params![binding.id.to_string()]
}

fn decode_admission(row: &Row) -> Result<AdmissionState, AuditTrailError> {
    Ok(AdmissionState {
        identity: decode_identity(row.get::<String>(0)?)?,
        generation: decode_generation(row.get::<String>(1)?)?,
        subject: serde_json::from_str(&row.get::<String>(2)?)?,
        media_access: decode_media_access(&row.get::<String>(4)?)?,
        revision: row.get(3)?,
    })
}

fn exact_participant(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
) -> Result<Option<ParticipantState>, AuditTrailError> {
    let mut rows = tx.query(
        &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.identity=? AND participant.room_sid=? AND participant.participant_sid=?"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(),
            evidence.room.as_str(), evidence.participant.as_str()],
    )?;
    rows.next_row().as_ref().map(decode_participant).transpose()
}

fn joined_participant(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
) -> Result<Option<ParticipantState>, AuditTrailError> {
    let mut rows = tx.query(
        &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.identity=? AND participant.departed=0 AND participant.pending_join=0"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
    )?;
    rows.next_row().as_ref().map(decode_participant).transpose()
}

/// Acceptance of an unseen SID is distinct from receipt ordering which
/// proves it is old, or simply cannot establish its order.
enum ObservationOrder {
    Newer,
    Older,
    Ambiguous,
}

fn observation_order(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
    reconciliation: bool,
) -> Result<ObservationOrder, AuditTrailError> {
    // The reconciler compared the complete durable snapshot sampled before
    // provider I/O, so the actual provider SID can resolve an otherwise
    // ambiguous timestamp. The exact tombstone check still runs first.
    if reconciliation {
        return Ok(ObservationOrder::Newer);
    }
    // Credential generation is the first ordering fence. Provider clocks
    // can move between deployments or room incarnations; timestamps from
    // a previous generation cannot reject the first exact observation of
    // the currently authorized generation. Within a generation, compare
    // provider event timestamps only. A snapshot has no provider time.
    let mut rows = tx.query(
        "SELECT COUNT(*), COUNT(event_at_ms), MAX(event_at_ms) FROM call_audit_participants \
         WHERE binding_id=? AND identity=? AND generation=? AND pending_join=0",
        crate::db_params![
            binding.id.to_string(),
            identity.as_jid().as_str(),
            generation_key(evidence.generation)
        ],
    )?;
    let row = rows.next_row().ok_or(AuditTrailError::InvalidRecord)?;
    let observations: i64 = row.get(0)?;
    let timestamped: i64 = row.get(1)?;
    let previous: Option<i64> = row.get(2)?;
    if observations == 0 {
        return Ok(ObservationOrder::Newer);
    }
    if let Some((old, new)) = previous.zip(evidence.event_at_ms) {
        if new < old {
            return Ok(ObservationOrder::Older);
        }
        if new > old && observations == timestamped {
            return Ok(ObservationOrder::Newer);
        }
    }
    // Unknown provider time on any relevant observation means a new SID
    // cannot conclusively be ordered without an exact provider snapshot.
    Ok(ObservationOrder::Ambiguous)
}

/// A participant row starts with the media access of its own admission and
/// keeps its own copy: the join record of an unordered receipt is written
/// later with the receipt's time, and must say what held then.
const ADMITTED_MEDIA_ACCESS_SQL: &str = "SELECT media_access FROM call_audit_admissions \
     WHERE binding_id=? AND identity=? AND generation=?";

fn insert_observation(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
    departed: bool,
    occurred_at_ms: i64,
) -> Result<(), AuditTrailError> {
    tx.execute(
        &format!("INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, event_at_ms, departed, accepted_at_ms, media_access) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ({ADMITTED_MEDIA_ACCESS_SQL}))"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation),
            evidence.room.as_str(), evidence.participant.as_str(), evidence.event_at_ms, i64::from(departed), occurred_at_ms,
            binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation)],
    )?;
    Ok(())
}

/// Keep an authenticated receipt whose timestamp cannot yet order a new
/// SID. Pending evidence neither counts as joined nor changes the accepted
/// provider watermark, and it is never published to projection as accepted.
fn insert_pending_join(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
    occurred_at_ms: i64,
    actor: &AuditActor,
) -> Result<(), AuditTrailError> {
    tx.execute(
        &format!("INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, event_at_ms, departed, accepted_at_ms, pending_join, pending_actor_json, pending_trace_id, media_access) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, 1, ?, ?, ({ADMITTED_MEDIA_ACCESS_SQL}))"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation),
            evidence.room.as_str(), evidence.participant.as_str(), evidence.event_at_ms, occurred_at_ms,
            serde_json::to_string(actor)?, current_trace_id().map(|id| id.to_string()),
            binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation)],
    )?;
    Ok(())
}

fn append_pending_join(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    state: &ParticipantState,
) -> Result<(), AuditTrailError> {
    let pending = state
        .pending
        .as_ref()
        .ok_or(AuditTrailError::InvalidRecord)?;
    let record = AuditRecord::for_binding(
        state.accepted_at_ms,
        binding,
        pending.trace_id,
        CallAuditEvent::ParticipantJoined {
            actor: pending.actor.clone(),
            subject: state.subject.clone(),
            media_access: Some(state.media_access),
            result: AuditResult::Succeeded,
        },
    )?;
    AuditTrailStore::append(tx, &record)
}

/// Definitive provider proof has resolved an ambiguous receipt as joined.
/// The original receipt's actor, time and trace are retained in its record.
fn promote_pending_join(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    state: &ParticipantState,
    accepted_at_ms: i64,
) -> Result<(), AuditTrailError> {
    let changed = tx.execute(
        "UPDATE call_audit_participants SET pending_join=0, pending_actor_json=NULL, pending_trace_id=NULL, accepted_at_ms=? \
         WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=1",
        crate::db_params![accepted_at_ms, binding.id.to_string(), state.identity.as_jid().as_str(), state.room.as_str(), state.participant.as_str()],
    )?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_pending_join(tx, binding, state)?;
    // A voice change confirmed while the receipt was unordered was held
    // back; it follows the join it belongs to.
    let mut rows = tx.query(
        ADMITTED_MEDIA_ACCESS_SQL,
        crate::db_params![
            binding.id.to_string(),
            state.identity.as_jid().as_str(),
            generation_key(state.generation)
        ],
    )?;
    let admitted = rows
        .next_row()
        .map(|row| decode_media_access(&row.get::<String>(0)?))
        .transpose()?;
    drop(rows);
    match admitted {
        Some(media_access) if media_access != state.media_access => {
            change_joined_media_access(tx, binding, state, media_access, accepted_at_ms)
        }
        _ => Ok(()),
    }
}

/// Move one joined participant row to `media_access` and record the change.
fn change_joined_media_access(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    state: &ParticipantState,
    media_access: MediaAccess,
    now_ms: i64,
) -> Result<(), AuditTrailError> {
    let changed = tx.execute(
        "UPDATE call_audit_participants SET media_access=? \
         WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=0",
        crate::db_params![media_access.as_str(), binding.id.to_string(), state.identity.as_jid().as_str(),
            state.room.as_str(), state.participant.as_str()],
    )?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_event(
        tx,
        binding,
        now_ms,
        CallAuditEvent::ParticipantMediaAccessChanged {
            actor: AuditActor::Service(AuditService::RoomVoice),
            subject: state.subject.clone(),
            media_access,
            result: AuditResult::Succeeded,
        },
    )
}

/// A matching actual leave establishes that this admitted media session
/// really occurred, but does not prove ordering against other live SIDs.
/// Record its join and leave in one transaction and tombstone only this SID.
fn settle_pending_departure(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    state: &ParticipantState,
    clock: EventClock,
    actor: AuditActor,
    reason: ParticipantLeaveReason,
) -> Result<(), AuditTrailError> {
    let changed = tx.execute(
        "UPDATE call_audit_participants SET pending_join=0, pending_actor_json=NULL, pending_trace_id=NULL, departed=1, accepted_at_ms=?, event_at_ms=? \
         WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=1",
        crate::db_params![clock.occurred_at_ms, state.event_at_ms.max(clock.event_at_ms), binding.id.to_string(),
            state.identity.as_jid().as_str(), state.room.as_str(), state.participant.as_str()],
    )?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_pending_join(tx, binding, state)?;
    append_event(
        tx,
        binding,
        clock.occurred_at_ms,
        CallAuditEvent::ParticipantLeft {
            actor,
            subject: state.subject.clone(),
            sfu: SfuId::of(binding),
            reason,
            result: AuditResult::Succeeded,
        },
    )
}

fn append_event(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    occurred_at_ms: i64,
    event: CallAuditEvent,
) -> Result<(), AuditTrailError> {
    let record = AuditRecord::for_binding(occurred_at_ms, binding, current_trace_id(), event)?;
    AuditTrailStore::append(tx, &record)
}

// A confirmed snapshot or RPC has no provider event timestamp. The local
// receipt/acceptance clock is separate from ordering authenticated events.
struct EventClock {
    occurred_at_ms: i64,
    event_at_ms: Option<i64>,
}

/// Durable ownership of this one participant-removal operation. A live
/// uncertainty claim may briefly outlive a terminal or pruned queue row;
/// a queued row by itself is not evidence that removal was in flight.
fn live_removal_token(
    tx: &mut WriteTransaction<'_, '_>,
    binding_id: BindingId,
    identity: &Identity,
    intent_id: &CallTeardownIntentId,
) -> Result<Option<Uuid>, AuditTrailError> {
    let mut rows = tx.query(
        "SELECT provider_operation_token FROM call_sfu_bindings WHERE binding_id=? AND ended_at_ms IS NULL \
         AND provider_operation_token IS NOT NULL AND provider_operation_key=? AND provider_operation_identity=?",
        crate::db_params![binding_id.to_string(), intent_id.as_str(), identity.as_jid().as_str()],
    )?;
    rows.next_row()
        .map(|row| {
            row.get::<String>(0)?
                .parse::<Uuid>()
                .map_err(|_| AuditTrailError::InvalidRecord)
        })
        .transpose()
}

/// New markers additionally require an eligible persisted owner-outbox job;
/// a permanently terminal or missing job never begins another removal.
fn eligible_removal_job(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    intent_id: &CallTeardownIntentId,
    evidence: &Evidence<'_>,
) -> Result<Option<ParticipantLeaveReason>, AuditTrailError> {
    let mut rows = tx.query(
        "SELECT action, retirement_cause, authorization_cause FROM call_teardown_outbox WHERE intent_id=? AND binding_id=? AND call_id=? AND identity=? \
         AND status IN ('queued','in-progress') \
         AND (room_sid IS NULL OR room_sid=?) AND (participant_sid IS NULL OR participant_sid=?) AND (occupant IS NULL OR occupant=?)",
        crate::db_params![intent_id.as_str(), binding.id.to_string(), binding.call_id.as_str(), identity.as_jid().as_str(), evidence.room.as_str(), evidence.participant.as_str(), generation_key(evidence.generation)],
    )?;
    let Some(row) = rows.next_row() else {
        return Ok(None);
    };
    let action: String = row.get(0)?;
    let retirement: i64 = row.get(1)?;
    let authorization: i64 = row.get(2)?;
    // Persistence codes belong to the teardown outbox schema. Only explicit
    // authenticated removal causes or an observed displacement authorize a
    // marker; legacy, voice-convergence and voluntary rechecks do not.
    Ok(match (action.as_str(), retirement, authorization) {
        ("retire_displaced_participant", 1, 0) => {
            Some(ParticipantLeaveReason::RemovedDisplacedDevice)
        }
        ("remove_participant" | "recheck_muc_authorization", 0, 2) => {
            Some(ParticipantLeaveReason::RemovedByModeration)
        }
        ("remove_participant" | "recheck_muc_authorization", 0, 3) => {
            Some(ParticipantLeaveReason::RemovedStaleAuthorization)
        }
        _ => None,
    })
}

fn depart(
    tx: &mut WriteTransaction<'_, '_>,
    binding: &CallBinding,
    identity: &Identity,
    state: ParticipantState,
    clock: EventClock,
    actor: AuditActor,
    reason: ParticipantLeaveReason,
) -> Result<(), AuditTrailError> {
    let removal_reason = match (&state.removal_intent_id, state.removal_operation_token) {
        (Some(intent_id), Some(token))
            if live_removal_token(tx, binding.id, identity, intent_id)? == Some(token) =>
        {
            state.removal_reason
        }
        _ => None,
    };
    let changed = tx
        .execute(
            "UPDATE call_audit_participants SET departed=1, accepted_at_ms=?, event_at_ms=?, removal_intent_id=NULL, removal_reason=NULL, removal_operation_token=NULL WHERE binding_id=? AND identity=? \
         AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=0",
            crate::db_params![
                clock.occurred_at_ms,
                state.event_at_ms.max(clock.event_at_ms),
                binding.id.to_string(),
                identity.as_jid().as_str(),
                state.room.as_str(),
                state.participant.as_str()
            ],
        )?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_event(
        tx,
        binding,
        clock.occurred_at_ms,
        CallAuditEvent::ParticipantLeft {
            actor,
            subject: state.subject,
            sfu: SfuId::of(binding),
            reason: removal_reason.unwrap_or(reason),
            result: AuditResult::Succeeded,
        },
    )
}

impl AuditTrailStore {
    /// Store the authenticated subject in the binding transaction prior to
    /// token publication. A refresh may not change this generation's subject.
    pub fn admit_participant(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        admission: &AuthorizedParticipant,
    ) -> Result<(), AuditTrailError> {
        if !admission_identity_matches(admission) || !active_binding(tx, binding, false)? {
            return Err(AuditTrailError::InvalidRecord);
        }
        let params = admission_params(binding, admission)?;
        let sql = if has_media_in_call(tx, binding, &admission.identity)? {
            ADMISSION_REFRESH_IN_CALL_SQL
        } else {
            ADMISSION_INSERT_SQL
        };
        if tx.execute(sql, params)? != 1 {
            return Err(AuditTrailError::InvalidRecord);
        }
        Ok(())
    }

    /// Record the media access the SFU has confirmed for `identity`, and
    /// return whether the trail gained a change record.
    ///
    /// The stored access is the state every replica shares, so this is a
    /// compare-and-set: a repeated confirmation writes nothing. Every
    /// admitted generation of the identity is updated, so a join accepted
    /// later starts with the confirmed value. A change is recorded only for
    /// a participant who has joined. An unordered join receipt is left as
    /// it was received; its change follows when the receipt is promoted.
    pub fn record_media_access(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        media_access: MediaAccess,
        now_ms: i64,
    ) -> Result<bool, AuditTrailError> {
        if !active_binding(tx, binding, true)? {
            return Ok(false);
        }
        tx.execute(
            "UPDATE call_audit_admissions SET media_access=? WHERE binding_id=? AND identity=? AND media_access<>?",
            crate::db_params![media_access.as_str(), binding.id.to_string(), identity.as_jid().as_str(), media_access.as_str()],
        )?;
        match joined_participant(tx, binding, identity)? {
            Some(joined) if joined.media_access != media_access => {
                change_joined_media_access(tx, binding, &joined, media_access, now_ms)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Use the same join grace for room limits and the moderator's
    /// snapshot. A lock can arrive long after the most recent admission.
    pub(crate) fn seat_holders(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        now_ms: i64,
    ) -> Result<Vec<Identity>, AuditTrailError> {
        let id = binding.id.to_string();
        let pending_since = now_ms.saturating_sub(PENDING_JOIN_MS);
        let mut rows = tx.query(
            SEATS_TAKEN_SQL,
            crate::db_params![id.as_str(), pending_since, id.as_str(), pending_since],
        )?;
        std::iter::from_fn(|| rows.next_row())
            .map(|row| decode_identity(row.get(0)?))
            .collect()
    }

    /// How many participants hold a seat in the call, not counting
    /// `admitting`: those the SFU reported joined and not departed, and those
    /// admitted or seen in an unordered join receipt within
    /// [`PENDING_JOIN_MS`] of the binding's latest admission. This is the
    /// count every replica shares. It is bounded, not exact: a join the SFU
    /// has not yet reported after the pending window is missed, which is why
    /// the room also carries the limit as its cap on the SFU.
    pub(crate) fn seats_taken(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        admitting: &[Identity],
    ) -> Result<usize, AuditTrailError> {
        let admitting: std::collections::HashSet<_> = admitting.iter().collect();
        Ok(
            Self::seat_holders(tx, binding, binding.last_admitted_at_ms)?
                .into_iter()
                .filter(|identity| !admitting.contains(identity))
                .count(),
        )
    }

    /// Accept a new provider participant only on the authorized exact binding
    /// and current admission. A same-SID replay is never a second join.
    pub fn observe_participant_join(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        observed: &ObservedCallSids,
        occurred_at_ms: i64,
        actor: AuditActor,
    ) -> Result<ParticipantObservation, AuditTrailError> {
        Self::accept_participant_join(
            tx,
            binding,
            identity,
            observed,
            occurred_at_ms,
            actor,
            false,
        )
    }

    fn accept_participant_join(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        observed: &ObservedCallSids,
        occurred_at_ms: i64,
        actor: AuditActor,
        definitive_provider_snapshot: bool,
    ) -> Result<ParticipantObservation, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(ParticipantObservation::Stale);
        };
        if !active_binding(tx, binding, false)? {
            return Ok(ParticipantObservation::Stale);
        }
        let pending = if let Some(exact) = exact_participant(tx, binding, identity, &evidence)? {
            if exact.generation != evidence.generation
                || exact.departed
                || !matches!(
                    current_subject(tx, binding, identity, &evidence)?,
                    SubjectResolution::Current(..)
                )
            {
                return Ok(ParticipantObservation::Stale);
            }
            if exact.pending.is_none() {
                return Ok(ParticipantObservation::Duplicate);
            }
            if !definitive_provider_snapshot {
                return Ok(ParticipantObservation::Ambiguous);
            }
            Some(exact)
        } else {
            None
        };
        let (subject, media_access) = match current_subject(tx, binding, identity, &evidence)? {
            SubjectResolution::Current(subject, media_access) => (subject, media_access),
            SubjectResolution::Superseded => return Ok(ParticipantObservation::Stale),
            SubjectResolution::Untracked => return Ok(ParticipantObservation::MissingAdmission),
        };
        match observation_order(
            tx,
            binding,
            identity,
            &evidence,
            definitive_provider_snapshot,
        )? {
            ObservationOrder::Newer => {}
            ObservationOrder::Older => return Ok(ParticipantObservation::Stale),
            ObservationOrder::Ambiguous => {
                insert_pending_join(tx, binding, identity, &evidence, occurred_at_ms, &actor)?;
                return Ok(ParticipantObservation::Ambiguous);
            }
        }
        if let Some(previous) = joined_participant(tx, binding, identity)? {
            let previous_event_at = if previous.generation == evidence.generation {
                evidence.event_at_ms
            } else {
                None
            };
            depart(
                tx,
                binding,
                identity,
                previous,
                EventClock {
                    occurred_at_ms,
                    event_at_ms: previous_event_at,
                },
                actor.clone(),
                ParticipantLeaveReason::Removed,
            )?;
        }
        if let Some(pending) = pending {
            promote_pending_join(tx, binding, &pending, occurred_at_ms)?;
            return Ok(ParticipantObservation::Applied);
        }
        insert_observation(tx, binding, identity, &evidence, false, occurred_at_ms)?;
        append_event(
            tx,
            binding,
            occurred_at_ms,
            CallAuditEvent::ParticipantJoined {
                actor,
                subject,
                media_access: Some(media_access),
                result: AuditResult::Succeeded,
            },
        )?;
        Ok(ParticipantObservation::Applied)
    }

    /// Accept a departure of the exact media incarnation, preserving the
    /// admitted subject even when its XMPP session is already gone. A leave
    /// can prove a participant existed despite a lost join delivery; record
    /// that departure, but do not invent a join timestamp.
    pub fn observe_participant_leave(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        observed: &ObservedCallSids,
        occurred_at_ms: i64,
        actor: AuditActor,
        reason: ParticipantLeaveReason,
    ) -> Result<ParticipantObservation, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(ParticipantObservation::Stale);
        };
        if !active_binding(tx, binding, true)? {
            return Ok(ParticipantObservation::Stale);
        }
        if let Some(exact) = exact_participant(tx, binding, identity, &evidence)? {
            if exact.generation != evidence.generation {
                return Ok(ParticipantObservation::Stale);
            }
            if exact.departed {
                // Retry projection cleanup only if no other joined SID
                // owns this identity and signaling still authorizes this
                // exact generation.
                return Ok(
                    if joined_participant(tx, binding, identity)?.is_some()
                        || !matches!(
                            current_subject(tx, binding, identity, &evidence)?,
                            SubjectResolution::Current(..)
                        )
                    {
                        ParticipantObservation::Stale
                    } else {
                        ParticipantObservation::Duplicate
                    },
                );
            }
            if evidence
                .event_at_ms
                .zip(exact.event_at_ms)
                .is_some_and(|(leave, join)| leave < join)
            {
                return Ok(ParticipantObservation::Stale);
            }
            let historical = matches!(
                current_subject(tx, binding, identity, &evidence)?,
                SubjectResolution::Superseded
            );
            if exact.pending.is_some() {
                let another_joined = joined_participant(tx, binding, identity)?.is_some();
                settle_pending_departure(
                    tx,
                    binding,
                    &exact,
                    EventClock {
                        occurred_at_ms,
                        event_at_ms: evidence.event_at_ms,
                    },
                    actor,
                    reason,
                )?;
                return Ok(if historical || another_joined {
                    ParticipantObservation::HistoricalDeparture
                } else {
                    ParticipantObservation::Applied
                });
            }
            depart(
                tx,
                binding,
                identity,
                exact,
                EventClock {
                    occurred_at_ms,
                    event_at_ms: evidence.event_at_ms,
                },
                actor,
                reason,
            )?;
            if historical {
                return Ok(ParticipantObservation::HistoricalDeparture);
            }
        } else {
            let subject = match current_subject(tx, binding, identity, &evidence)? {
                SubjectResolution::Current(subject, _) => subject,
                SubjectResolution::Superseded => return Ok(ParticipantObservation::Stale),
                SubjectResolution::Untracked => {
                    return Ok(ParticipantObservation::MissingAdmission)
                }
            };
            if joined_participant(tx, binding, identity)?.is_some() {
                return Ok(ParticipantObservation::Stale);
            }
            match observation_order(tx, binding, identity, &evidence, false)? {
                ObservationOrder::Newer => {}
                ObservationOrder::Older => return Ok(ParticipantObservation::Stale),
                ObservationOrder::Ambiguous => return Ok(ParticipantObservation::Ambiguous),
            }
            insert_observation(tx, binding, identity, &evidence, true, occurred_at_ms)?;
            append_event(
                tx,
                binding,
                occurred_at_ms,
                CallAuditEvent::ParticipantLeft {
                    actor,
                    subject,
                    sfu: SfuId::of(binding),
                    reason,
                    result: AuditResult::Succeeded,
                },
            )?;
        }
        Ok(ParticipantObservation::Applied)
    }

    /// A deferred SID-only provider departure must not clear a newer
    /// signaling/media projection. Resolve its generation from the exact
    /// durable row, not from any currently connected XMPP session.
    pub fn departure_projection_current(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        room_sid: &RoomSid,
        participant_sid: &ParticipantSid,
        signed_generation: Option<OccupancySessionGeneration>,
    ) -> Result<bool, AuditTrailError> {
        if !active_binding(tx, binding, true)?
            || joined_participant(tx, binding, identity)?.is_some()
        {
            return Ok(false);
        }
        let mut evidence = Evidence {
            room: room_sid,
            participant: participant_sid,
            generation: signed_generation,
            event_at_ms: None,
        };
        let Some(exact) = exact_participant(tx, binding, identity, &evidence)? else {
            // An identity with no admission remains a genuinely untracked
            // legacy receipt. Tracked media without an exact tombstone
            // requires current signed generation evidence; a deferred
            // SID-only retry cannot invent it and must leave projection
            // cleanup to definitive provider reconciliation.
            return Ok(match current_subject(tx, binding, identity, &evidence)? {
                SubjectResolution::Untracked => true,
                SubjectResolution::Current(..) => signed_generation.is_some(),
                SubjectResolution::Superseded => false,
            });
        };
        evidence.generation = exact.generation;
        Ok(exact.departed
            && matches!(
                current_subject(tx, binding, identity, &evidence)?,
                SubjectResolution::Current(..)
            ))
    }

    /// Terminal CAS and residual participant departures commit together.
    /// Remove only the transient observation/admission state, never an
    /// audit record. No future observation can revive an ended binding.
    pub fn close_participants(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        occurred_at_ms: i64,
        actor: AuditActor,
        reason: ParticipantLeaveReason,
    ) -> Result<(), AuditTrailError> {
        let mut terminal = tx.query(
            "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND call_id=? AND provider_id=? AND ended_at_ms IS NOT NULL",
            crate::db_params![binding.id.to_string(), binding.call_id.as_str(), binding.provider_id.to_string()],
        )?;
        if terminal.next_row().is_none() {
            return Err(AuditTrailError::InvalidRecord);
        }
        drop(terminal);
        let mut rows = tx.query(
            "SELECT admission.subject_json FROM call_audit_participants AS participant JOIN call_audit_admissions AS admission \
                ON participant.binding_id=admission.binding_id AND participant.identity=admission.identity AND participant.generation=admission.generation \
                WHERE participant.binding_id=? AND participant.departed=0 AND participant.pending_join=0",
            crate::db_params![binding.id.to_string()],
        )?;
        let mut subjects = Vec::new();
        while let Some(row) = rows.next_row() {
            subjects.push(serde_json::from_str(&row.get::<String>(0)?)?);
        }
        drop(rows);
        // Terminal CAS requires no live provider-operation claim. Any
        // residual removal marker is therefore not evidence of removal;
        // use only the confirmed terminal action's actual reason.
        for subject in subjects {
            append_event(
                tx,
                binding,
                occurred_at_ms,
                CallAuditEvent::ParticipantLeft {
                    actor: actor.clone(),
                    subject,
                    sfu: SfuId::of(binding),
                    reason,
                    result: AuditResult::Succeeded,
                },
            )?;
        }
        tx.execute(
            "DELETE FROM call_audit_participants WHERE binding_id=?",
            crate::db_params![binding.id.to_string()],
        )?;
        tx.execute(
            "DELETE FROM call_audit_admissions WHERE binding_id=?",
            crate::db_params![binding.id.to_string()],
        )?;
        Ok(())
    }
}

impl AuditTrailStore {
    /// Capture joined devices when the owner first requests termination.
    pub(crate) fn active_devices(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
    ) -> Result<Vec<FullJid>, AuditTrailError> {
        let mut rows = tx.query(
            "SELECT DISTINCT identity FROM call_audit_participants
             WHERE binding_id=? AND departed=0 AND pending_join=0 ORDER BY identity",
            snapshot_params(binding),
        )?;
        let mut devices = Vec::new();
        while let Some(row) = rows.next_row() {
            let jid = row
                .get::<String>(0)?
                .parse()
                .map_err(|_| AuditTrailError::InvalidRecord)?;
            devices.push(jid);
        }
        Ok(devices)
    }

    /// Capture the observation's DB fence before asynchronous provider I/O.
    pub fn participant_snapshot(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
    ) -> Result<ParticipantSnapshot, AuditTrailError> {
        let mut participants = Vec::new();
        let mut rows = tx.query(&SNAPSHOT_PARTICIPANTS_SQL, snapshot_params(binding))?;
        while let Some(row) = rows.next_row() {
            participants.push(decode_participant(&row)?);
        }
        drop(rows);
        let mut admissions = Vec::new();
        let mut rows = tx.query(SNAPSHOT_ADMISSIONS_SQL, snapshot_params(binding))?;
        while let Some(row) = rows.next_row() {
            admissions.push(decode_admission(&row)?);
        }
        Ok(ParticipantSnapshot {
            binding_id: binding.id,
            participants,
            admissions,
        })
    }

    /// [`Self::participant_snapshot`] on a read transaction, for a snapshot
    /// that is compared again later and fences no write of its own.
    pub async fn participant_snapshot_read(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
    ) -> Result<ParticipantSnapshot, AuditTrailError> {
        let mut participants = Vec::new();
        let mut rows = tx
            .query(&SNAPSHOT_PARTICIPANTS_SQL, snapshot_params(binding))
            .await?;
        while let Some(row) = rows.next().await? {
            participants.push(decode_participant(&row)?);
        }
        drop(rows);
        let mut admissions = Vec::new();
        let mut rows = tx
            .query(SNAPSHOT_ADMISSIONS_SQL, snapshot_params(binding))
            .await?;
        while let Some(row) = rows.next().await? {
            admissions.push(decode_admission(&row)?);
        }
        Ok(ParticipantSnapshot {
            binding_id: binding.id,
            participants,
            admissions,
        })
    }

    /// Accept a complete authenticated provider snapshot for the exact
    /// room SID. An observation arriving while the probe was in flight
    /// invalidates all its decisions. Never treat an ambiguous identity
    /// (missing generation, SID or binding metadata) as confirmed absence.
    pub fn reconcile_participants(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        before: &ParticipantSnapshot,
        room_sid: &RoomSid,
        occupancy: &RoomOccupancy,
        now_ms: i64,
    ) -> Result<(), AuditTrailError> {
        let exact_room = binding.observed_room_sid.as_ref() == Some(room_sid);
        let attributed_rotation = occupancy.waddle.iter().any(|live| {
            live.binding_id == Some(binding.id)
                && live.participant_sid.is_some()
                && occupancy
                    .waddle
                    .iter()
                    .filter(|other| other.identity == live.identity)
                    .count()
                    == 1
                && before
                    .admissions
                    .iter()
                    .filter(|admission| admission.identity == live.identity)
                    .max_by_key(|admission| admission.revision)
                    .is_some_and(|admission| admission.generation == live.media_generation)
        });
        if (!exact_room && !attributed_rotation)
            || !active_binding(tx, binding, false)?
            || &Self::participant_snapshot(tx, binding)? != before
        {
            return Ok(());
        }
        let actor = AuditActor::Service(AuditService::SfuReconciliation);
        // Provider occupancy snapshots carry no provider-event timestamp.
        // Receipt time is used only for the accepted record and grace fence.
        for live in &occupancy.waddle {
            if live.binding_id != Some(binding.id)
                || live.participant_sid.is_none()
                || occupancy
                    .waddle
                    .iter()
                    .filter(|other| other.identity == live.identity)
                    .count()
                    != 1
            {
                continue;
            }
            let evidence = ObservedCallSids {
                binding_id: live.binding_id,
                room_sid: Some(room_sid.clone()),
                participant_sid: live.participant_sid.clone(),
                media_generation: live.media_generation,
                observed_event_at: None,
            };
            // Unknown/older admissions are not evidence of an accepted
            // participant. Do not infer an actor from provider metadata.
            Self::accept_participant_join(
                tx,
                binding,
                &live.identity,
                &evidence,
                now_ms,
                actor.clone(),
                true,
            )?;
        }
        const ABSENCE_GRACE_MS: i64 = 30_000;
        for old in &before.participants {
            if old.departed
                || old.pending.is_some()
                || (!attributed_rotation && old.room != *room_sid)
                || old.accepted_at_ms > now_ms.saturating_sub(ABSENCE_GRACE_MS)
                || occupancy
                    .waddle
                    .iter()
                    .any(|live| live.identity == old.identity)
            {
                continue;
            }
            // No ambiguity remains: this identity is entirely absent in a
            // complete snapshot of its exact room, or an attributed rotation
            // of that room, and no concurrent DB observation or admission
            // changed while we were probing.
            depart(
                tx,
                binding,
                &old.identity,
                old.clone(),
                EventClock {
                    occurred_at_ms: now_ms,
                    event_at_ms: None,
                },
                actor.clone(),
                ParticipantLeaveReason::Left,
            )?;
        }
        Ok(())
    }

    /// Recover a missed media join for an authorized removal's stable exact
    /// provider sample. This narrowly allows an admitted historical
    /// generation to be observed after a newer signaling grant, never
    /// reviving an exact tombstone. A single exact current provider identity
    /// can disprove a different durable joined SID. No signaling projection
    /// is authorized by this observation.
    /// Caller must hold the exact provider-operation claim, prove intent
    /// generation/SID and provider identity uniqueness against the complete
    /// stable sample, and commit only with the exact removal marker.
    pub fn recover_participant_for_removal(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        before: &ParticipantSnapshot,
        identity: &Identity,
        observed: &ObservedCallSids,
        now_ms: i64,
    ) -> Result<ParticipantObservation, AuditTrailError> {
        let Some(mut evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(ParticipantObservation::Stale);
        };
        if !active_binding(tx, binding, false)?
            || &Self::participant_snapshot(tx, binding)? != before
        {
            return Ok(ParticipantObservation::Stale);
        }
        let pending = if let Some(exact) = exact_participant(tx, binding, identity, &evidence)? {
            if exact.departed || exact.generation != evidence.generation {
                return Ok(ParticipantObservation::Stale);
            }
            if exact.pending.is_none() {
                return Ok(ParticipantObservation::Duplicate);
            }
            Some(exact)
        } else {
            None
        };
        let Some(admission) = before.admissions.iter().find(|admission| {
            &admission.identity == identity && admission.generation == evidence.generation
        }) else {
            return Ok(ParticipantObservation::MissingAdmission);
        };
        if let Some(previous) = joined_participant(tx, binding, identity)? {
            depart(
                tx,
                binding,
                identity,
                previous,
                EventClock {
                    occurred_at_ms: now_ms,
                    event_at_ms: None,
                },
                AuditActor::Service(AuditService::SfuReconciliation),
                ParticipantLeaveReason::Left,
            )?;
        }
        // A stable provider sample proves current media, not a provider
        // event's timestamp. Never manufacture a historical join clock.
        if let Some(pending) = pending {
            promote_pending_join(tx, binding, &pending, now_ms)?;
            return Ok(ParticipantObservation::Applied);
        }
        evidence.event_at_ms = None;
        insert_observation(tx, binding, identity, &evidence, false, now_ms)?;
        append_event(
            tx,
            binding,
            now_ms,
            CallAuditEvent::ParticipantJoined {
                actor: AuditActor::Service(AuditService::SfuReconciliation),
                subject: admission.subject.clone(),
                media_access: Some(admission.media_access),
                result: AuditResult::Succeeded,
            },
        )?;
        Ok(ParticipantObservation::Applied)
    }

    /// A stable exact provider sample may still show media for a participant
    /// whose lifecycle departure was already recorded. Its authorized RPC
    /// cleanup must not create a second join or leave for that tombstone.
    pub fn is_departed_exact_participant(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
    ) -> Result<bool, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(false);
        };
        if !active_binding(tx, binding, true)?
            || live_removal_token(tx, binding.id, identity, intent_id)?.is_none()
            || eligible_removal_job(tx, binding, identity, intent_id, &evidence)?.is_none()
        {
            return Ok(false);
        }
        Ok(exact_participant(tx, binding, identity, &evidence)?
            .is_some_and(|state| state.departed && state.generation == evidence.generation))
    }

    /// Best-effort audit attribution from provider occupancy already read
    /// by the guarded removal path. No further provider probe is needed.
    /// Partial room proof can only identify an existing exact joined row;
    /// complete proof may recover an admitted missing join if it does not
    /// contradict another accepted participant. A false result does not
    /// revoke provider removal authority; the caller owns enforcement.
    pub fn prepare_observed_participant_removal(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
        now_ms: i64,
    ) -> Result<bool, AuditTrailError> {
        if observed.binding_id != Some(binding.id)
            || observed.participant_sid.is_none()
            || !active_binding(tx, binding, true)?
            || live_removal_token(tx, binding.id, identity, intent_id)?.is_none()
        {
            return Ok(false);
        }
        let joined = joined_participant(tx, binding, identity)?;
        let mut proof = observed.clone();
        let complete_room = proof.room_sid.is_some();
        if !complete_room {
            let Some(row) = joined.as_ref() else {
                return Ok(false);
            };
            if proof.participant_sid.as_ref() != Some(&row.participant)
                || proof.media_generation != row.generation
            {
                return Ok(false);
            }
            proof.room_sid = Some(row.room.clone());
        }
        let Some(evidence) = Evidence::from_observation(binding, &proof) else {
            return Ok(false);
        };
        if eligible_removal_job(tx, binding, identity, intent_id, &evidence)?.is_none() {
            return Ok(false);
        }
        if joined.is_some() {
            // A partial or non-stable provider lookup may not displace an
            // independently accepted different SID.
            return Self::mark_participant_removal(tx, binding, intent_id, identity, &proof);
        }
        if !complete_room {
            return Ok(false);
        }
        let before = Self::participant_snapshot(tx, binding)?;
        let recovered =
            Self::recover_participant_for_removal(tx, binding, &before, identity, &proof, now_ms)?;
        if !matches!(
            recovered,
            ParticipantObservation::Applied | ParticipantObservation::Duplicate
        ) {
            return Ok(false);
        }
        // Eligibility and the exact writer claim are unchanged; if marking
        // somehow fails the caller must roll back this optional audit unit.
        if !Self::mark_participant_removal(tx, binding, intent_id, identity, &proof)? {
            return Err(AuditTrailError::InvalidRecord);
        }
        Ok(true)
    }

    /// Mark an authorized removal before issuing the provider RPC under
    /// the binding's identity-scoped operation claim. Never mark an
    /// observation whose supplied exact evidence disagrees with the row.
    pub fn mark_participant_removal(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
    ) -> Result<bool, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(false);
        };
        if !active_binding(tx, binding, true)? {
            return Ok(false);
        }
        let Some(token) = live_removal_token(tx, binding.id, identity, intent_id)? else {
            return Ok(false);
        };
        let Some(reason) = eligible_removal_job(tx, binding, identity, intent_id, &evidence)?
        else {
            return Ok(false);
        };
        Self::clear_unowned_participant_removals(tx, binding.id)?;
        let Some(row) = joined_participant(tx, binding, identity)? else {
            return Ok(false);
        };
        if evidence.room != &row.room
            || evidence.participant != &row.participant
            || evidence.generation != row.generation
        {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=?, removal_reason=?, removal_operation_token=? WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=0 AND (removal_intent_id IS NULL OR (removal_intent_id=? AND removal_operation_token=?))",
            crate::db_params![intent_id.as_str(), removal_reason_code(reason), token.to_string(), binding.id.to_string(), identity.as_jid().as_str(), row.room.as_str(), row.participant.as_str(), intent_id.as_str(), token.to_string()],
        )?;
        Ok(changed == 1)
    }

    /// Provider confirmation settles only the participants marked by this
    /// exact authorized operation. A webhook which won the race already
    /// recorded the departure, and is not recorded a second time here.
    pub fn finish_participant_removal(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        now_ms: i64,
        actor: AuditActor,
    ) -> Result<(), AuditTrailError> {
        let mut rows = tx.query(
            &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.removal_intent_id=? AND participant.departed=0 AND participant.pending_join=0"),
            crate::db_params![binding.id.to_string(), intent_id.as_str()],
        )?;
        let mut removed = Vec::new();
        while let Some(row) = rows.next_row() {
            removed.push(decode_participant(&row)?);
        }
        drop(rows);
        for row in removed {
            let identity = row.identity.clone();
            let Some(token) = row.removal_operation_token else {
                return Err(AuditTrailError::InvalidRecord);
            };
            if live_removal_token(tx, binding.id, &identity, intent_id)? != Some(token) {
                continue;
            }
            depart(
                tx,
                binding,
                &identity,
                row,
                EventClock {
                    occurred_at_ms: now_ms,
                    event_at_ms: None,
                },
                actor.clone(),
                ParticipantLeaveReason::Removed,
            )?;
        }
        Self::clear_participant_removal(tx, binding.id, intent_id)?;
        Ok(())
    }

    /// A definitive no-op or abandoned settled intent has no authority to
    /// classify a later independent departure as a removal. Never clear
    /// an exact still-live uncertainty claim merely because its job ended.
    pub fn clear_participant_removal(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
        intent_id: &CallTeardownIntentId,
    ) -> Result<(), AuditTrailError> {
        tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=NULL, removal_reason=NULL, removal_operation_token=NULL WHERE binding_id=? AND removal_intent_id=? AND departed=0 AND NOT EXISTS (\
             SELECT 1 FROM call_sfu_bindings AS binding WHERE binding.binding_id=call_audit_participants.binding_id AND binding.ended_at_ms IS NULL \
             AND binding.provider_operation_token IS NOT NULL AND binding.provider_operation_key=call_audit_participants.removal_intent_id \
             AND binding.provider_operation_identity=call_audit_participants.identity \
             AND binding.provider_operation_token=call_audit_participants.removal_operation_token)",
            crate::db_params![binding_id.to_string(), intent_id.as_str()],
        )?;
        Ok(())
    }

    /// A forced drain can take over a settled earlier operation. Clear any
    /// older orphaned markers, preserving whatever exact operation is live.
    pub fn clear_unowned_participant_removals(
        tx: &mut WriteTransaction<'_, '_>,
        binding_id: BindingId,
    ) -> Result<(), AuditTrailError> {
        tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=NULL, removal_reason=NULL, removal_operation_token=NULL WHERE binding_id=? AND removal_intent_id IS NOT NULL AND departed=0 AND NOT EXISTS (\
             SELECT 1 FROM call_sfu_bindings AS binding WHERE binding.binding_id=call_audit_participants.binding_id AND binding.ended_at_ms IS NULL \
             AND binding.provider_operation_token IS NOT NULL AND binding.provider_operation_key=call_audit_participants.removal_intent_id \
             AND binding.provider_operation_identity=call_audit_participants.identity \
             AND binding.provider_operation_token=call_audit_participants.removal_operation_token)",
            crate::db_params![binding_id.to_string()],
        )?;
        Ok(())
    }
}
