use std::str::FromStr;

use jid::{BareJid, FullJid};
use waddle_sfu::{
    CallBindingId, CallGeneration, CallId, ParticipantRemovalCause, ParticipantSid, RoomSid,
    SessionBinding,
};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::CallTeardownOutboxError;
use super::{
    AuthorizationRecheckCause, CallTeardownIntent, CallTeardownIntentId, CallTeardownJob,
    CallTeardownLastError, CallTeardownProducingNode, CallTeardownStatus, ClaimToken,
    RetirementCause, TeardownTarget,
};
use crate::db::Row;

pub(super) fn decode_job(row: &Row) -> Result<CallTeardownJob, CallTeardownOutboxError> {
    let action = row.get::<String>(4)?;
    let identity = row.get::<Option<String>>(2)?;
    let room_jid = row.get::<Option<String>>(3)?;
    let participant_sid = row.get::<Option<String>>(7)?;
    let thread = ThreadPayloadColumns {
        thread_id: row.get::<Option<String>>(15)?,
        anchor_origin_id: row.get::<Option<String>>(16)?,
        thread_started_at_ms: row.get::<Option<i64>>(17)?,
        thread_ended_at_ms: row.get::<Option<i64>>(18)?,
        expected_admission_ms: row.get::<Option<i64>>(23)?,
    };
    let retirement_cause = match row.get::<i64>(24)? {
        0 => RetirementCause::Unattributed,
        1 if action == "retire_displaced_participant" => RetirementCause::Displaced,
        2 if action == "retire_displaced_participant" => RetirementCause::Departed,
        _ => return Err(CallTeardownOutboxError::InvalidTargetShape(action)),
    };
    let authorization_cause = AuthorizationRecheckCause::from_db_value(row.get(25)?)
        .filter(|cause| match action.as_str() {
            "recheck_muc_authorization" => true,
            "remove_participant" => matches!(
                cause,
                AuthorizationRecheckCause::Legacy | AuthorizationRecheckCause::Removal(_)
            ),
            _ => *cause == AuthorizationRecheckCause::Legacy,
        })
        .ok_or_else(|| CallTeardownOutboxError::InvalidTargetShape(action.clone()))?;
    let authorization_cause = match row.get::<i64>(26)? {
        0 => authorization_cause,
        1 if action == "remove_participant"
            && authorization_cause
                == AuthorizationRecheckCause::Removal(
                    ParticipantRemovalCause::AuthorizationRevoked,
                ) =>
        {
            AuthorizationRecheckCause::Removal(ParticipantRemovalCause::ObservedRevokedCredential)
        }
        _ => return Err(CallTeardownOutboxError::InvalidTargetShape(action)),
    };
    let target = decode_target(
        &action,
        identity,
        room_jid,
        participant_sid,
        thread,
        retirement_cause,
        authorization_cause,
    )?;
    let generation = row
        .get::<Option<i64>>(5)?
        .map(|value| {
            if value <= 0 {
                return Err(CallTeardownOutboxError::InvalidGeneration(value));
            }
            let value = u64::try_from(value)
                .map_err(|_| CallTeardownOutboxError::InvalidGeneration(value))?;
            Ok(CallGeneration::try_from(value)?)
        })
        .transpose()?;
    let job = CallTeardownJob {
        intent_id: CallTeardownIntentId::from_stored(row.get(0)?),
        intent: CallTeardownIntent {
            call_id: CallId::try_new(row.get::<String>(1)?)?,
            binding_id: row
                .get::<Option<String>>(22)?
                .map(|value| {
                    uuid::Uuid::parse_str(&value)
                        .map(CallBindingId::from_uuid)
                        .map_err(|_| CallTeardownOutboxError::InvalidBindingId(value))
                })
                .transpose()?,
            target,
            generation,
            occupant: row
                .get::<Option<String>>(20)?
                .map(|value| {
                    OccupancySessionGeneration::from_str(&value)
                        .map_err(|_| CallTeardownOutboxError::InvalidOccupantGeneration(value))
                })
                .transpose()?,
            unbound_occupant: match row.get::<Option<String>>(21)?.as_deref() {
                Some("teardown") => waddle_sfu::UnboundOccupantPolicy::TearDown,
                Some("keep") | None => waddle_sfu::UnboundOccupantPolicy::Keep,
                Some(other) => {
                    return Err(CallTeardownOutboxError::InvalidUnboundOccupantPolicy(
                        other.to_string(),
                    ));
                }
            },
            room_sid: row
                .get::<Option<String>>(6)?
                .map(RoomSid::try_new)
                .transpose()?,
            session: row
                .get::<Option<String>>(19)?
                .map(SessionBinding::try_new)
                .transpose()?,
        },
        producing_node: row
            .get::<Option<String>>(8)?
            .map(CallTeardownProducingNode::from_db_value)
            .transpose()?,
        status: CallTeardownStatus::from_db_value(row.get(9)?)?,
        attempt_count: row.get(10)?,
        last_error: row
            .get::<Option<String>>(11)?
            .map(CallTeardownLastError::from_db_value),
        next_attempt_at_ms: row.get(12)?,
        claim_token: row.get::<Option<String>>(13)?.map(ClaimToken::from_stored),
        created_at_ms: row.get(14)?,
    };
    job.intent.validate_retirement_evidence()?;
    Ok(job)
}

/// The `call_thread_end_retry` payload columns, grouped so the row
/// decoder's signature stays reviewable.
struct ThreadPayloadColumns {
    thread_id: Option<String>,
    anchor_origin_id: Option<String>,
    thread_started_at_ms: Option<i64>,
    thread_ended_at_ms: Option<i64>,
    expected_admission_ms: Option<i64>,
}

fn decode_target(
    action: &str,
    identity: Option<String>,
    room_jid: Option<String>,
    participant_sid: Option<String>,
    thread: ThreadPayloadColumns,
    retirement_cause: RetirementCause,
    authorization_cause: AuthorizationRecheckCause,
) -> Result<TeardownTarget, CallTeardownOutboxError> {
    match action {
        "recheck_muc_authorization" => match (identity, room_jid, participant_sid) {
            (Some(identity), Some(room_jid), None) if !identity.is_empty() => {
                Ok(TeardownTarget::MucAuthorizationRecheck {
                    identity: FullJid::from_str(&identity)
                        .map_err(|_| CallTeardownOutboxError::InvalidFullJid(identity))?,
                    room_jid: BareJid::from_str(&room_jid)
                        .map_err(|_| CallTeardownOutboxError::InvalidBareJid(room_jid))?,
                    cause: authorization_cause,
                })
            }
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "retire_displaced_participant" => match (identity, room_jid, participant_sid) {
            (Some(identity), None, participant_sid) if !identity.is_empty() => {
                Ok(TeardownTarget::DisplacedParticipant {
                    identity: FullJid::from_str(&identity)
                        .map_err(|_| CallTeardownOutboxError::InvalidFullJid(identity))?,
                    participant_sid: participant_sid.map(ParticipantSid::try_new).transpose()?,
                    cause: retirement_cause,
                })
            }
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "remove_participant" => match (identity, room_jid) {
            (Some(identity), None) if !identity.is_empty() => {
                let identity = FullJid::from_str(&identity)
                    .map_err(|_| CallTeardownOutboxError::InvalidFullJid(identity))?;
                let participant_sid = participant_sid.map(ParticipantSid::try_new).transpose()?;
                Ok(match authorization_cause {
                    AuthorizationRecheckCause::Removal(cause) => {
                        TeardownTarget::RemovedParticipant {
                            identity,
                            participant_sid,
                            cause,
                        }
                    }
                    _ => TeardownTarget::Participant {
                        identity,
                        participant_sid,
                    },
                })
            }
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "delete_room" if identity.is_none() && room_jid.is_none() && participant_sid.is_none() => {
            Ok(TeardownTarget::Room)
        }
        "muji_presence_clear_only" => match (identity, room_jid, participant_sid) {
            (Some(departed), Some(room_jid), None) if !departed.is_empty() => {
                Ok(TeardownTarget::MujiPresenceClearOnly {
                    departed: FullJid::from_str(&departed)
                        .map_err(|_| CallTeardownOutboxError::InvalidFullJid(departed))?,
                    room_jid: BareJid::from_str(&room_jid)
                        .map_err(|_| CallTeardownOutboxError::InvalidBareJid(room_jid))?,
                })
            }
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "muji_presence_clear" => match (identity, room_jid) {
            (Some(departed), Some(room_jid)) if !departed.is_empty() => {
                Ok(TeardownTarget::MujiPresenceClear {
                    departed: FullJid::from_str(&departed)
                        .map_err(|_| CallTeardownOutboxError::InvalidFullJid(departed))?,
                    room_jid: BareJid::from_str(&room_jid)
                        .map_err(|_| CallTeardownOutboxError::InvalidBareJid(room_jid))?,
                    participant_sid: participant_sid.map(ParticipantSid::try_new).transpose()?,
                })
            }
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "muji_room_sweep" => match (identity, room_jid, participant_sid) {
            (None, Some(room_jid), None) => Ok(TeardownTarget::MujiRoomSweep {
                expected_admission_ms: thread.expected_admission_ms,
                room_jid: BareJid::from_str(&room_jid)
                    .map_err(|_| CallTeardownOutboxError::InvalidBareJid(room_jid))?,
            }),
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "call_thread_end_retry" => match (
            identity,
            room_jid,
            participant_sid,
            thread.thread_id,
            thread.anchor_origin_id,
            thread.thread_started_at_ms,
            thread.thread_ended_at_ms,
        ) {
            (
                None,
                Some(room_jid),
                None,
                Some(thread_id),
                Some(anchor_origin_id),
                Some(thread_started_at_ms),
                Some(thread_ended_at_ms),
            ) if !anchor_origin_id.is_empty() => Ok(TeardownTarget::CallThreadEndRetry {
                room_jid: BareJid::from_str(&room_jid)
                    .map_err(|_| CallTeardownOutboxError::InvalidBareJid(room_jid))?,
                thread_id: waddle_xmpp_core::mam::ThreadId::try_new(thread_id).ok_or_else(
                    || CallTeardownOutboxError::InvalidTargetShape(action.to_owned()),
                )?,
                anchor_origin_id: waddle_xmpp_core::xep0359::OriginId::new(anchor_origin_id),
                started: chrono::DateTime::from_timestamp_millis(thread_started_at_ms).ok_or_else(
                    || CallTeardownOutboxError::InvalidTargetShape(action.to_owned()),
                )?,
                ended: chrono::DateTime::from_timestamp_millis(thread_ended_at_ms).ok_or_else(
                    || CallTeardownOutboxError::InvalidTargetShape(action.to_owned()),
                )?,
            }),
            _ => Err(CallTeardownOutboxError::InvalidTargetShape(
                action.to_owned(),
            )),
        },
        "delete_room" => Err(CallTeardownOutboxError::InvalidTargetShape(
            action.to_owned(),
        )),
        _ => Err(CallTeardownOutboxError::InvalidAction(action.to_owned())),
    }
}
