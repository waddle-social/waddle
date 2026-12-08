//! Durable accepted media observations, scoped to one call binding.
//! Admission is not a join: it records the subject assigned before a
//! token is published. Only an authenticated provider observation of that
//! exact binding, generation and SID can turn it into a joined participant.

use opentelemetry::trace::TraceId;
use uuid::Uuid;
use waddle_sfu::{Identity, ObservedCallSids, ParticipantSid, RoomOccupancy, RoomSid};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::{
    current_trace_id, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailError,
    AuditTrailStore, CallAuditEvent, CallParticipant, ParticipantLeaveReason,
};
use crate::call_binding::{BindingId, CallBinding};
use crate::call_teardown_outbox::CallTeardownIntentId;
use crate::db::{Row, Transaction};

/// Subject and exact identity authorized by signaling, never supplied by the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedParticipant {
    pub identity: Identity,
    pub generation: Option<OccupancySessionGeneration>,
    pub subject: CallParticipant,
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
        identity: decode_identity(row.get::<String>(7)?)?,
        removal_intent_id,
        removal_reason,
        removal_operation_token,
        pending,
    })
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
}

/// Verify the durable row rather than relying on a binding snapshot from a
/// caller that might predate drain, terminalization or a different call.
async fn active_binding(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    allow_drain: bool,
) -> Result<bool, AuditTrailError> {
    let mut rows = tx
        .query(
            "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND call_id=? AND provider_id=? \
         AND ended_at_ms IS NULL AND (?=1 OR termination_requested_at_ms IS NULL)",
            crate::db_params![
                binding.id.to_string(),
                binding.call_id.as_str(),
                binding.provider_id.to_string(),
                i64::from(allow_drain)
            ],
        )
        .await?;
    Ok(rows.next().await?.is_some())
}

enum SubjectResolution {
    Current(CallParticipant),
    Superseded,
    Untracked,
}

async fn current_subject(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
) -> Result<SubjectResolution, AuditTrailError> {
    let mut rows = tx
        .query(
            "SELECT generation, subject_json FROM call_audit_admissions \
         WHERE binding_id=? AND identity=? ORDER BY admission_revision DESC LIMIT 1",
            crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok(SubjectResolution::Untracked);
    };
    if row.get::<String>(0)? != generation_key(evidence.generation) {
        return Ok(SubjectResolution::Superseded);
    }
    Ok(SubjectResolution::Current(serde_json::from_str(
        &row.get::<String>(1)?,
    )?))
}

const PARTICIPANT_SELECT: &str = "SELECT participant.generation, participant.room_sid, participant.participant_sid, participant.event_at_ms, participant.accepted_at_ms, participant.departed, admission.subject_json, participant.identity, participant.removal_intent_id, participant.removal_reason, participant.pending_join, participant.pending_actor_json, participant.pending_trace_id, participant.removal_operation_token \
    FROM call_audit_participants AS participant JOIN call_audit_admissions AS admission \
    ON participant.binding_id=admission.binding_id AND participant.identity=admission.identity AND participant.generation=admission.generation";

async fn exact_participant(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
) -> Result<Option<ParticipantState>, AuditTrailError> {
    let mut rows = tx.query(
        &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.identity=? AND participant.room_sid=? AND participant.participant_sid=?"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(),
            evidence.room.as_str(), evidence.participant.as_str()],
    ).await?;
    rows.next()
        .await?
        .as_ref()
        .map(decode_participant)
        .transpose()
}

async fn joined_participant(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
) -> Result<Option<ParticipantState>, AuditTrailError> {
    let mut rows = tx.query(
        &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.identity=? AND participant.departed=0 AND participant.pending_join=0"),
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
    ).await?;
    rows.next()
        .await?
        .as_ref()
        .map(decode_participant)
        .transpose()
}

/// Acceptance of an unseen SID is distinct from receipt ordering which
/// proves it is old, or simply cannot establish its order.
enum ObservationOrder {
    Newer,
    Older,
    Ambiguous,
}

async fn observation_order(
    tx: &mut Transaction<'_>,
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
    let mut rows = tx
        .query(
            "SELECT COUNT(*), COUNT(event_at_ms), MAX(event_at_ms) FROM call_audit_participants \
         WHERE binding_id=? AND identity=? AND generation=? AND pending_join=0",
            crate::db_params![
                binding.id.to_string(),
                identity.as_jid().as_str(),
                generation_key(evidence.generation)
            ],
        )
        .await?;
    let row = rows.next().await?.ok_or(AuditTrailError::InvalidRecord)?;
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

async fn insert_observation(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
    departed: bool,
    occurred_at_ms: i64,
) -> Result<(), AuditTrailError> {
    tx.execute(
        "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, event_at_ms, departed, accepted_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation),
            evidence.room.as_str(), evidence.participant.as_str(), evidence.event_at_ms, i64::from(departed), occurred_at_ms],
    ).await?;
    Ok(())
}

/// Keep an authenticated receipt whose timestamp cannot yet order a new
/// SID. Pending evidence neither counts as joined nor changes the accepted
/// provider watermark, and it is never published to projection as accepted.
async fn insert_pending_join(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
    evidence: &Evidence<'_>,
    occurred_at_ms: i64,
    actor: &AuditActor,
) -> Result<(), AuditTrailError> {
    tx.execute(
        "INSERT INTO call_audit_participants (binding_id, identity, generation, room_sid, participant_sid, event_at_ms, departed, accepted_at_ms, pending_join, pending_actor_json, pending_trace_id) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, 1, ?, ?)",
        crate::db_params![binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation),
            evidence.room.as_str(), evidence.participant.as_str(), evidence.event_at_ms, occurred_at_ms,
            serde_json::to_string(actor)?, current_trace_id().map(|id| id.to_string())],
    ).await?;
    Ok(())
}

async fn append_pending_join(
    tx: &mut Transaction<'_>,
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
            result: AuditResult::Succeeded,
        },
    )?;
    AuditTrailStore::append(tx, &record).await
}

/// Definitive provider proof has resolved an ambiguous receipt as joined.
/// The original receipt's actor, time and trace are retained in its record.
async fn promote_pending_join(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    state: &ParticipantState,
    accepted_at_ms: i64,
) -> Result<(), AuditTrailError> {
    let changed = tx.execute(
        "UPDATE call_audit_participants SET pending_join=0, pending_actor_json=NULL, pending_trace_id=NULL, accepted_at_ms=? \
         WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND pending_join=1",
        crate::db_params![accepted_at_ms, binding.id.to_string(), state.identity.as_jid().as_str(), state.room.as_str(), state.participant.as_str()],
    ).await?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_pending_join(tx, binding, state).await
}

/// A matching actual leave establishes that this admitted media session
/// really occurred, but does not prove ordering against other live SIDs.
/// Record its join and leave in one transaction and tombstone only this SID.
async fn settle_pending_departure(
    tx: &mut Transaction<'_>,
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
    ).await?;
    if changed != 1 {
        return Err(AuditTrailError::InvalidRecord);
    }
    append_pending_join(tx, binding, state).await?;
    append_event(
        tx,
        binding,
        clock.occurred_at_ms,
        CallAuditEvent::ParticipantLeft {
            actor,
            subject: state.subject.clone(),
            reason,
            result: AuditResult::Succeeded,
        },
    )
    .await
}

async fn append_event(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    occurred_at_ms: i64,
    event: CallAuditEvent,
) -> Result<(), AuditTrailError> {
    let record = AuditRecord::for_binding(occurred_at_ms, binding, current_trace_id(), event)?;
    AuditTrailStore::append(tx, &record).await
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
async fn live_removal_token(
    tx: &mut Transaction<'_>,
    binding_id: BindingId,
    identity: &Identity,
    intent_id: &CallTeardownIntentId,
) -> Result<Option<Uuid>, AuditTrailError> {
    let mut rows = tx.query(
        "SELECT provider_operation_token FROM call_sfu_bindings WHERE binding_id=? AND ended_at_ms IS NULL \
         AND provider_operation_token IS NOT NULL AND provider_operation_key=? AND provider_operation_identity=?",
        crate::db_params![binding_id.to_string(), intent_id.as_str(), identity.as_jid().as_str()],
    ).await?;
    rows.next()
        .await?
        .map(|row| {
            row.get::<String>(0)?
                .parse::<Uuid>()
                .map_err(|_| AuditTrailError::InvalidRecord)
        })
        .transpose()
}

/// New markers additionally require an eligible persisted owner-outbox job;
/// a permanently terminal or missing job never begins another removal.
async fn eligible_removal_job(
    tx: &mut Transaction<'_>,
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
    ).await?;
    let Some(row) = rows.next().await? else {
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

async fn depart(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    identity: &Identity,
    state: ParticipantState,
    clock: EventClock,
    actor: AuditActor,
    reason: ParticipantLeaveReason,
) -> Result<(), AuditTrailError> {
    let removal_reason = match (&state.removal_intent_id, state.removal_operation_token) {
        (Some(intent_id), Some(token))
            if live_removal_token(tx, binding.id, identity, intent_id).await? == Some(token) =>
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
        )
        .await?;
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
            reason: removal_reason.unwrap_or(reason),
            result: AuditResult::Succeeded,
        },
    )
    .await
}

impl AuditTrailStore {
    /// Store the authenticated subject in the binding transaction prior to
    /// token publication. A refresh may not change this generation's subject.
    pub async fn admit_participant(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        admission: &AuthorizedParticipant,
    ) -> Result<(), AuditTrailError> {
        let identity_matches = match &admission.subject {
            CallParticipant::Member(account) | CallParticipant::Visitor(account) => {
                admission.identity.as_jid().to_bare() == account.account
            }
            CallParticipant::Guest(guest) => admission.identity.as_jid() == &guest.temporary_jid,
        };
        if !identity_matches || !active_binding(tx, binding, false).await? {
            return Err(AuditTrailError::InvalidRecord);
        }
        // Validate the subject against the call's typed room/initiator scope
        // using the same contract as the eventual append.
        AuditRecord::for_binding(
            binding.last_admitted_at_ms,
            binding,
            None,
            CallAuditEvent::ParticipantJoined {
                actor: AuditActor::Participant(admission.subject.clone()),
                subject: admission.subject.clone(),
                result: AuditResult::Succeeded,
            },
        )?;
        let changed = tx.execute(
            "INSERT INTO call_audit_admissions (binding_id, identity, generation, subject_json, admission_revision) VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(binding_id, identity, generation) DO UPDATE SET admission_revision=excluded.admission_revision \
             WHERE subject_json=excluded.subject_json AND admission_revision <= excluded.admission_revision",
            crate::db_params![binding.id.to_string(), admission.identity.as_jid().as_str(), generation_key(admission.generation),
                serde_json::to_string(&admission.subject)?, binding.last_admitted_at_ms],
        ).await?;
        if changed != 1 {
            return Err(AuditTrailError::InvalidRecord);
        }
        Ok(())
    }

    /// Accept a new provider participant only on the authorized exact binding
    /// and current admission. A same-SID replay is never a second join.
    pub async fn observe_participant_join(
        tx: &mut Transaction<'_>,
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
        .await
    }

    async fn accept_participant_join(
        tx: &mut Transaction<'_>,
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
        if !active_binding(tx, binding, false).await? {
            return Ok(ParticipantObservation::Stale);
        }
        let pending =
            if let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? {
                if exact.generation != evidence.generation
                    || exact.departed
                    || !matches!(
                        current_subject(tx, binding, identity, &evidence).await?,
                        SubjectResolution::Current(_)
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
        let subject = match current_subject(tx, binding, identity, &evidence).await? {
            SubjectResolution::Current(subject) => subject,
            SubjectResolution::Superseded => return Ok(ParticipantObservation::Stale),
            SubjectResolution::Untracked => return Ok(ParticipantObservation::MissingAdmission),
        };
        match observation_order(
            tx,
            binding,
            identity,
            &evidence,
            definitive_provider_snapshot,
        )
        .await?
        {
            ObservationOrder::Newer => {}
            ObservationOrder::Older => return Ok(ParticipantObservation::Stale),
            ObservationOrder::Ambiguous => {
                insert_pending_join(tx, binding, identity, &evidence, occurred_at_ms, &actor)
                    .await?;
                return Ok(ParticipantObservation::Ambiguous);
            }
        }
        if let Some(previous) = joined_participant(tx, binding, identity).await? {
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
            )
            .await?;
        }
        if let Some(pending) = pending {
            promote_pending_join(tx, binding, &pending, occurred_at_ms).await?;
            return Ok(ParticipantObservation::Applied);
        }
        insert_observation(tx, binding, identity, &evidence, false, occurred_at_ms).await?;
        append_event(
            tx,
            binding,
            occurred_at_ms,
            CallAuditEvent::ParticipantJoined {
                actor,
                subject,
                result: AuditResult::Succeeded,
            },
        )
        .await?;
        Ok(ParticipantObservation::Applied)
    }

    /// Accept a departure of the exact media incarnation, preserving the
    /// admitted subject even when its XMPP session is already gone. A leave
    /// can prove a participant existed despite a lost join delivery; record
    /// that departure, but do not invent a join timestamp.
    pub async fn observe_participant_leave(
        tx: &mut Transaction<'_>,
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
        if !active_binding(tx, binding, true).await? {
            return Ok(ParticipantObservation::Stale);
        }
        if let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? {
            if exact.generation != evidence.generation {
                return Ok(ParticipantObservation::Stale);
            }
            if exact.departed {
                // Retry projection cleanup only if no other joined SID
                // owns this identity and signaling still authorizes this
                // exact generation.
                return Ok(
                    if joined_participant(tx, binding, identity).await?.is_some()
                        || !matches!(
                            current_subject(tx, binding, identity, &evidence).await?,
                            SubjectResolution::Current(_)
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
                current_subject(tx, binding, identity, &evidence).await?,
                SubjectResolution::Superseded
            );
            if exact.pending.is_some() {
                let another_joined = joined_participant(tx, binding, identity).await?.is_some();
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
                )
                .await?;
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
            )
            .await?;
            if historical {
                return Ok(ParticipantObservation::HistoricalDeparture);
            }
        } else {
            let subject = match current_subject(tx, binding, identity, &evidence).await? {
                SubjectResolution::Current(subject) => subject,
                SubjectResolution::Superseded => return Ok(ParticipantObservation::Stale),
                SubjectResolution::Untracked => {
                    return Ok(ParticipantObservation::MissingAdmission)
                }
            };
            if joined_participant(tx, binding, identity).await?.is_some() {
                return Ok(ParticipantObservation::Stale);
            }
            match observation_order(tx, binding, identity, &evidence, false).await? {
                ObservationOrder::Newer => {}
                ObservationOrder::Older => return Ok(ParticipantObservation::Stale),
                ObservationOrder::Ambiguous => return Ok(ParticipantObservation::Ambiguous),
            }
            insert_observation(tx, binding, identity, &evidence, true, occurred_at_ms).await?;
            append_event(
                tx,
                binding,
                occurred_at_ms,
                CallAuditEvent::ParticipantLeft {
                    actor,
                    subject,
                    reason,
                    result: AuditResult::Succeeded,
                },
            )
            .await?;
        }
        Ok(ParticipantObservation::Applied)
    }

    /// A deferred SID-only provider departure must not clear a newer
    /// signaling/media projection. Resolve its generation from the exact
    /// durable row, not from any currently connected XMPP session.
    pub async fn departure_projection_current(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        identity: &Identity,
        room_sid: &RoomSid,
        participant_sid: &ParticipantSid,
        signed_generation: Option<OccupancySessionGeneration>,
    ) -> Result<bool, AuditTrailError> {
        if !active_binding(tx, binding, true).await?
            || joined_participant(tx, binding, identity).await?.is_some()
        {
            return Ok(false);
        }
        let mut evidence = Evidence {
            room: room_sid,
            participant: participant_sid,
            generation: signed_generation,
            event_at_ms: None,
        };
        let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? else {
            // An identity with no admission remains a genuinely untracked
            // legacy receipt. Tracked media without an exact tombstone
            // requires current signed generation evidence; a deferred
            // SID-only retry cannot invent it and must leave projection
            // cleanup to definitive provider reconciliation.
            return Ok(
                match current_subject(tx, binding, identity, &evidence).await? {
                    SubjectResolution::Untracked => true,
                    SubjectResolution::Current(_) => signed_generation.is_some(),
                    SubjectResolution::Superseded => false,
                },
            );
        };
        evidence.generation = exact.generation;
        Ok(exact.departed
            && matches!(
                current_subject(tx, binding, identity, &evidence).await?,
                SubjectResolution::Current(_)
            ))
    }

    /// Terminal CAS and residual participant departures commit together.
    /// Remove only the transient observation/admission state, never an
    /// audit record. No future observation can revive an ended binding.
    pub async fn close_participants(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        occurred_at_ms: i64,
        actor: AuditActor,
        reason: ParticipantLeaveReason,
    ) -> Result<(), AuditTrailError> {
        let mut terminal = tx.query(
            "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND call_id=? AND provider_id=? AND ended_at_ms IS NOT NULL",
            crate::db_params![binding.id.to_string(), binding.call_id.as_str(), binding.provider_id.to_string()],
        ).await?;
        if terminal.next().await?.is_none() {
            return Err(AuditTrailError::InvalidRecord);
        }
        drop(terminal);
        let mut rows = tx.query(
            "SELECT admission.subject_json FROM call_audit_participants AS participant JOIN call_audit_admissions AS admission \
                ON participant.binding_id=admission.binding_id AND participant.identity=admission.identity AND participant.generation=admission.generation \
                WHERE participant.binding_id=? AND participant.departed=0 AND participant.pending_join=0",
            crate::db_params![binding.id.to_string()],
        ).await?;
        let mut subjects = Vec::new();
        while let Some(row) = rows.next().await? {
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
                    reason,
                    result: AuditResult::Succeeded,
                },
            )
            .await?;
        }
        tx.execute(
            "DELETE FROM call_audit_participants WHERE binding_id=?",
            crate::db_params![binding.id.to_string()],
        )
        .await?;
        tx.execute(
            "DELETE FROM call_audit_admissions WHERE binding_id=?",
            crate::db_params![binding.id.to_string()],
        )
        .await?;
        Ok(())
    }
}

impl AuditTrailStore {
    /// Capture the observation's DB fence before asynchronous provider I/O.
    pub async fn participant_snapshot(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
    ) -> Result<ParticipantSnapshot, AuditTrailError> {
        let mut participants = Vec::new();
        let mut rows = tx.query(
            &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? ORDER BY participant.identity, participant.room_sid, participant.participant_sid"),
            crate::db_params![binding.id.to_string()],
        ).await?;
        while let Some(row) = rows.next().await? {
            participants.push(decode_participant(&row)?);
        }
        drop(rows);
        let mut admissions = Vec::new();
        let mut rows = tx.query(
            "SELECT identity, generation, subject_json, admission_revision FROM call_audit_admissions WHERE binding_id=? ORDER BY identity, generation",
            crate::db_params![binding.id.to_string()],
        ).await?;
        while let Some(row) = rows.next().await? {
            admissions.push(AdmissionState {
                identity: decode_identity(row.get::<String>(0)?)?,
                generation: decode_generation(row.get::<String>(1)?)?,
                subject: serde_json::from_str(&row.get::<String>(2)?)?,
                revision: row.get(3)?,
            });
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
    pub async fn reconcile_participants(
        tx: &mut Transaction<'_>,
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
            || !active_binding(tx, binding, false).await?
            || &Self::participant_snapshot(tx, binding).await? != before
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
            )
            .await?;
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
            )
            .await?;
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
    pub async fn recover_participant_for_removal(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        before: &ParticipantSnapshot,
        identity: &Identity,
        observed: &ObservedCallSids,
        now_ms: i64,
    ) -> Result<ParticipantObservation, AuditTrailError> {
        let Some(mut evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(ParticipantObservation::Stale);
        };
        if !active_binding(tx, binding, false).await?
            || &Self::participant_snapshot(tx, binding).await? != before
        {
            return Ok(ParticipantObservation::Stale);
        }
        let pending =
            if let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? {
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
        if let Some(previous) = joined_participant(tx, binding, identity).await? {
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
            )
            .await?;
        }
        // A stable provider sample proves current media, not a provider
        // event's timestamp. Never manufacture a historical join clock.
        if let Some(pending) = pending {
            promote_pending_join(tx, binding, &pending, now_ms).await?;
            return Ok(ParticipantObservation::Applied);
        }
        evidence.event_at_ms = None;
        insert_observation(tx, binding, identity, &evidence, false, now_ms).await?;
        append_event(
            tx,
            binding,
            now_ms,
            CallAuditEvent::ParticipantJoined {
                actor: AuditActor::Service(AuditService::SfuReconciliation),
                subject: admission.subject.clone(),
                result: AuditResult::Succeeded,
            },
        )
        .await?;
        Ok(ParticipantObservation::Applied)
    }

    /// A stable exact provider sample may still show media for a participant
    /// whose lifecycle departure was already recorded. Its authorized RPC
    /// cleanup must not create a second join or leave for that tombstone.
    pub async fn is_departed_exact_participant(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
    ) -> Result<bool, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(false);
        };
        if !active_binding(tx, binding, true).await?
            || live_removal_token(tx, binding.id, identity, intent_id)
                .await?
                .is_none()
            || eligible_removal_job(tx, binding, identity, intent_id, &evidence)
                .await?
                .is_none()
        {
            return Ok(false);
        }
        Ok(exact_participant(tx, binding, identity, &evidence)
            .await?
            .is_some_and(|state| state.departed && state.generation == evidence.generation))
    }

    /// Best-effort audit attribution from provider occupancy already read
    /// by the guarded removal path. No further provider probe is needed.
    /// Partial room proof can only identify an existing exact joined row;
    /// complete proof may recover an admitted missing join if it does not
    /// contradict another accepted participant. A false result does not
    /// revoke provider removal authority; the caller owns enforcement.
    pub async fn prepare_observed_participant_removal(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
        now_ms: i64,
    ) -> Result<bool, AuditTrailError> {
        if observed.binding_id != Some(binding.id)
            || observed.participant_sid.is_none()
            || !active_binding(tx, binding, true).await?
            || live_removal_token(tx, binding.id, identity, intent_id)
                .await?
                .is_none()
        {
            return Ok(false);
        }
        let joined = joined_participant(tx, binding, identity).await?;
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
        if eligible_removal_job(tx, binding, identity, intent_id, &evidence)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        if joined.is_some() {
            // A partial or non-stable provider lookup may not displace an
            // independently accepted different SID.
            return Self::mark_participant_removal(tx, binding, intent_id, identity, &proof).await;
        }
        if !complete_room {
            return Ok(false);
        }
        let before = Self::participant_snapshot(tx, binding).await?;
        let recovered =
            Self::recover_participant_for_removal(tx, binding, &before, identity, &proof, now_ms)
                .await?;
        if !matches!(
            recovered,
            ParticipantObservation::Applied | ParticipantObservation::Duplicate
        ) {
            return Ok(false);
        }
        // Eligibility and the exact writer claim are unchanged; if marking
        // somehow fails the caller must roll back this optional audit unit.
        if !Self::mark_participant_removal(tx, binding, intent_id, identity, &proof).await? {
            return Err(AuditTrailError::InvalidRecord);
        }
        Ok(true)
    }

    /// Mark an authorized removal before issuing the provider RPC under
    /// the binding's identity-scoped operation claim. Never mark an
    /// observation whose supplied exact evidence disagrees with the row.
    pub async fn mark_participant_removal(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        identity: &Identity,
        observed: &ObservedCallSids,
    ) -> Result<bool, AuditTrailError> {
        let Some(evidence) = Evidence::from_observation(binding, observed) else {
            return Ok(false);
        };
        if !active_binding(tx, binding, true).await? {
            return Ok(false);
        }
        let Some(token) = live_removal_token(tx, binding.id, identity, intent_id).await? else {
            return Ok(false);
        };
        let Some(reason) =
            eligible_removal_job(tx, binding, identity, intent_id, &evidence).await?
        else {
            return Ok(false);
        };
        Self::clear_unowned_participant_removals(tx, binding.id).await?;
        let Some(row) = joined_participant(tx, binding, identity).await? else {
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
        ).await?;
        Ok(changed == 1)
    }

    /// Provider confirmation settles only the participants marked by this
    /// exact authorized operation. A webhook which won the race already
    /// recorded the departure, and is not recorded a second time here.
    pub async fn finish_participant_removal(
        tx: &mut Transaction<'_>,
        binding: &CallBinding,
        intent_id: &CallTeardownIntentId,
        now_ms: i64,
        actor: AuditActor,
    ) -> Result<(), AuditTrailError> {
        let mut rows = tx.query(
            &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.removal_intent_id=? AND participant.departed=0 AND participant.pending_join=0"),
            crate::db_params![binding.id.to_string(), intent_id.as_str()],
        ).await?;
        let mut removed = Vec::new();
        while let Some(row) = rows.next().await? {
            removed.push(decode_participant(&row)?);
        }
        drop(rows);
        for row in removed {
            let identity = row.identity.clone();
            let Some(token) = row.removal_operation_token else {
                return Err(AuditTrailError::InvalidRecord);
            };
            if live_removal_token(tx, binding.id, &identity, intent_id).await? != Some(token) {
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
            )
            .await?;
        }
        Self::clear_participant_removal(tx, binding.id, intent_id).await?;
        Ok(())
    }

    /// A definitive no-op or abandoned settled intent has no authority to
    /// classify a later independent departure as a removal. Never clear
    /// an exact still-live uncertainty claim merely because its job ended.
    pub async fn clear_participant_removal(
        tx: &mut Transaction<'_>,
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
        ).await?;
        Ok(())
    }

    /// A forced drain can take over a settled earlier operation. Clear any
    /// older orphaned markers, preserving whatever exact operation is live.
    pub async fn clear_unowned_participant_removals(
        tx: &mut Transaction<'_>,
        binding_id: BindingId,
    ) -> Result<(), AuditTrailError> {
        tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=NULL, removal_reason=NULL, removal_operation_token=NULL WHERE binding_id=? AND removal_intent_id IS NOT NULL AND departed=0 AND NOT EXISTS (\
             SELECT 1 FROM call_sfu_bindings AS binding WHERE binding.binding_id=call_audit_participants.binding_id AND binding.ended_at_ms IS NULL \
             AND binding.provider_operation_token IS NOT NULL AND binding.provider_operation_key=call_audit_participants.removal_intent_id \
             AND binding.provider_operation_identity=call_audit_participants.identity \
             AND binding.provider_operation_token=call_audit_participants.removal_operation_token)",
            crate::db_params![binding_id.to_string()],
        ).await?;
        Ok(())
    }
}
