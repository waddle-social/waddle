//! Durable accepted media observations, scoped to one call binding.
//! Admission is not a join: it records the subject assigned before a
//! token is published. Only an authenticated provider observation of that
//! exact binding, generation and SID can turn it into a joined participant.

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
    Duplicate,
    /// The exact current authorized identity has an unseen provider SID,
    /// but the receipt's timestamp cannot order it against durable evidence.
    /// Do not mutate the audit observation; a definitive provider snapshot
    /// may settle it.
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
}

fn generation_key(generation: Option<OccupancySessionGeneration>) -> String {
    generation
        .map(|generation| generation.to_string())
        .unwrap_or_default()
}

fn decode_participant(row: &Row) -> Result<ParticipantState, AuditTrailError> {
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
        removal_intent_id: row
            .get::<Option<String>>(8)?
            .map(CallTeardownIntentId::from_stored),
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

const PARTICIPANT_SELECT: &str = "SELECT participant.generation, participant.room_sid, participant.participant_sid, participant.event_at_ms, participant.accepted_at_ms, participant.departed, admission.subject_json, participant.identity, participant.removal_intent_id \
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
        &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.identity=? AND participant.departed=0"),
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
    let mut rows = tx
        .query(
            "SELECT event_at_ms FROM call_audit_participants WHERE binding_id=? AND identity=? \
         ORDER BY event_at_ms DESC LIMIT 1",
            crate::db_params![binding.id.to_string(), identity.as_jid().as_str()],
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok(ObservationOrder::Newer);
    };
    let previous: Option<i64> = row.get(0)?;
    drop(rows);
    if let Some((old, new)) = previous.zip(evidence.event_at_ms) {
        if new > old {
            return Ok(ObservationOrder::Newer);
        }
        if new < old {
            return Ok(ObservationOrder::Older);
        }
    }
    // LiveKit timestamps have only second precision. A newly authorized
    // generation's first signed media observation is evidence independent
    // of this timestamp: its credential did not exist in the old generation.
    // Another SID within an already observed generation remains ambiguous
    // and must wait for a definitive provider snapshot.
    if evidence.generation.is_some() {
        let mut rows = tx.query(
            "SELECT 1 FROM call_audit_participants WHERE binding_id=? AND identity=? AND generation=? LIMIT 1",
            crate::db_params![binding.id.to_string(), identity.as_jid().as_str(), generation_key(evidence.generation)],
        ).await?;
        if rows.next().await?.is_none() {
            return Ok(ObservationOrder::Newer);
        }
    }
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

async fn append_event(
    tx: &mut Transaction<'_>,
    binding: &CallBinding,
    occurred_at_ms: i64,
    event: CallAuditEvent,
) -> Result<(), AuditTrailError> {
    let record = AuditRecord::for_binding(occurred_at_ms, binding, current_trace_id(), event)?;
    AuditTrailStore::append(tx, &record).await
}

/// Synthetic observations from confirmed provider work have the same
/// whole-second timestamp precision as the provider's webhook.
fn provider_watermark_ms(now_ms: i64) -> i64 {
    now_ms.div_euclid(1000).saturating_mul(1000)
}

struct EventClock {
    occurred_at_ms: i64,
    event_at_ms: Option<i64>,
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
    let changed = tx
        .execute(
            "UPDATE call_audit_participants SET departed=1, accepted_at_ms=?, event_at_ms=?, removal_intent_id=NULL WHERE binding_id=? AND identity=? \
         AND room_sid=? AND participant_sid=? AND departed=0",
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
            reason: if state.removal_intent_id.is_some() {
                ParticipantLeaveReason::Removed
            } else {
                reason
            },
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
        if let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? {
            return Ok(
                if exact.generation != evidence.generation
                    || exact.departed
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
            ObservationOrder::Ambiguous => return Ok(ParticipantObservation::Ambiguous),
        }
        if let Some(previous) = joined_participant(tx, binding, identity).await? {
            depart(
                tx,
                binding,
                identity,
                previous,
                EventClock {
                    occurred_at_ms,
                    event_at_ms: evidence.event_at_ms,
                },
                actor.clone(),
                ParticipantLeaveReason::Removed,
            )
            .await?;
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
                return Ok(ParticipantObservation::Duplicate);
            }
            if evidence
                .event_at_ms
                .zip(exact.event_at_ms)
                .is_some_and(|(leave, join)| leave < join)
            {
                return Ok(ParticipantObservation::Stale);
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
            "SELECT admission.subject_json, participant.removal_intent_id FROM call_audit_participants AS participant JOIN call_audit_admissions AS admission \
                ON participant.binding_id=admission.binding_id AND participant.identity=admission.identity AND participant.generation=admission.generation \
                WHERE participant.binding_id=? AND participant.departed=0",
            crate::db_params![binding.id.to_string()],
        ).await?;
        let mut subjects = Vec::new();
        while let Some(row) = rows.next().await? {
            subjects.push((
                serde_json::from_str(&row.get::<String>(0)?)?,
                row.get::<Option<String>>(1)?.is_some(),
            ));
        }
        drop(rows);
        for (subject, removed) in subjects {
            append_event(
                tx,
                binding,
                occurred_at_ms,
                CallAuditEvent::ParticipantLeft {
                    actor: actor.clone(),
                    subject,
                    reason: if removed {
                        ParticipantLeaveReason::Removed
                    } else {
                        reason
                    },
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
        // LiveKit webhook createdAt has only second precision. Do not
        // assign a synthetic millisecond watermark that an exact same-second
        // departure could never meet.
        let provider_watermark_ms = provider_watermark_ms(now_ms);
        let snapshot_time = chrono::DateTime::from_timestamp_millis(provider_watermark_ms);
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
                observed_event_at: snapshot_time,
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
                    event_at_ms: Some(provider_watermark_ms),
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
    /// generation to be observed after a newer signaling grant, but cannot
    /// displace another already joined SID or revive an exact tombstone.
    /// Caller must hold the exact provider-operation claim and prove intent
    /// generation and SID against the stable sample.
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
        if let Some(exact) = exact_participant(tx, binding, identity, &evidence).await? {
            return Ok(
                if exact.departed || exact.generation != evidence.generation {
                    ParticipantObservation::Stale
                } else {
                    ParticipantObservation::Duplicate
                },
            );
        }
        let Some(admission) = before.admissions.iter().find(|admission| {
            &admission.identity == identity && admission.generation == evidence.generation
        }) else {
            return Ok(ParticipantObservation::MissingAdmission);
        };
        if joined_participant(tx, binding, identity).await?.is_some() {
            return Ok(ParticipantObservation::Stale);
        }
        evidence.event_at_ms = Some(provider_watermark_ms(now_ms));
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
        if (observed.participant_sid.is_none() && observed.media_generation.is_none())
            || !active_binding(tx, binding, true).await?
            || observed.binding_id.is_some_and(|id| id != binding.id)
        {
            return Ok(false);
        }
        let Some(row) = joined_participant(tx, binding, identity).await? else {
            return Ok(false);
        };
        if observed
            .room_sid
            .as_ref()
            .is_some_and(|sid| sid != &row.room)
            || observed
                .participant_sid
                .as_ref()
                .is_some_and(|sid| sid != &row.participant)
            || observed
                .media_generation
                .is_some_and(|generation| Some(generation) != row.generation)
        {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=? WHERE binding_id=? AND identity=? AND room_sid=? AND participant_sid=? AND departed=0 AND (removal_intent_id IS NULL OR removal_intent_id=?)",
            crate::db_params![intent_id.as_str(), binding.id.to_string(), identity.as_jid().as_str(), row.room.as_str(), row.participant.as_str(), intent_id.as_str()],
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
            &format!("{PARTICIPANT_SELECT} WHERE participant.binding_id=? AND participant.removal_intent_id=? AND participant.departed=0"),
            crate::db_params![binding.id.to_string(), intent_id.as_str()],
        ).await?;
        let mut removed = Vec::new();
        while let Some(row) = rows.next().await? {
            removed.push(decode_participant(&row)?);
        }
        drop(rows);
        for row in removed {
            let identity = row.identity.clone();
            depart(
                tx,
                binding,
                &identity,
                row,
                EventClock {
                    occurred_at_ms: now_ms,
                    event_at_ms: Some(provider_watermark_ms(now_ms)),
                },
                actor.clone(),
                ParticipantLeaveReason::Removed,
            )
            .await?;
        }
        Ok(())
    }

    /// A definitive no-op or abandoned settled intent has no authority to
    /// classify a later independent departure as a removal.
    pub async fn clear_participant_removal(
        tx: &mut Transaction<'_>,
        binding_id: BindingId,
        intent_id: &CallTeardownIntentId,
    ) -> Result<(), AuditTrailError> {
        tx.execute(
            "UPDATE call_audit_participants SET removal_intent_id=NULL WHERE binding_id=? AND removal_intent_id=? AND departed=0",
            crate::db_params![binding_id.to_string(), intent_id.as_str()],
        ).await?;
        Ok(())
    }
}
