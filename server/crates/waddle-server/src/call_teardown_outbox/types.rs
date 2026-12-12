use jid::{BareJid, FullJid};
use thiserror::Error;
use waddle_sfu::{
    CallBindingId, CallGeneration, CallId, ParticipantRemovalCause, ParticipantSid, RoomSid,
    SessionBinding, SfuError,
};
use waddle_xmpp::ownership::NodeIdentity;
use waddle_xmpp_core::OccupancySessionGeneration;

use crate::db::DatabaseError;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallTeardownIntentId(pub(crate) String);

impl CallTeardownIntentId {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// Rehydrate an id we previously wrote (the queued-dedupe read
    /// path); never used for externally-supplied strings.
    pub(crate) fn from_stored(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClaimToken(String);

impl ClaimToken {
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub(crate) fn from_stored(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The exact process incarnation that produced a node-local 1:1 teardown.
///
/// The outbox can live in a clustered database, while raw 1:1 call
/// registries are process-local. Keeping this typed instead of passing the
/// stored `TEXT` through the drain prevents a foreign process from treating
/// an opaque database string as local authority.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallTeardownProducingNode(NodeIdentity);

impl CallTeardownProducingNode {
    pub(crate) fn from_node_identity(identity: NodeIdentity) -> Self {
        Self(identity)
    }

    pub(crate) fn node_identity(&self) -> &NodeIdentity {
        &self.0
    }

    pub(crate) fn as_db_value(&self) -> Result<String, CallTeardownOutboxError> {
        serde_json::to_string(&(&self.0.node_id, &self.0.node_epoch))
            .map_err(CallTeardownOutboxError::EncodeProducingNode)
    }

    pub(crate) fn from_db_value(value: String) -> Result<Self, CallTeardownOutboxError> {
        let (node_id, node_epoch): (String, String) = serde_json::from_str(&value)
            .map_err(|source| CallTeardownOutboxError::InvalidProducingNode { value, source })?;
        Ok(Self(NodeIdentity::new(node_id, node_epoch)))
    }
}

/// A SID/generation-fenced retirement can be either authorized media
/// displacement or cleanup of a confirmed voluntary departure. Provider
/// execution is identical; the durable audit attribution is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetirementCause {
    /// Historical intent did not persist which of the two causes applied.
    Unattributed,
    Displaced,
    Departed,
}

/// The durable origin of an authorization recheck. A current non-occupant
/// can be evicted for any recheck, but that does not prove a moderator acted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthorizationRecheckCause {
    Legacy,
    VoiceConvergence,
    Removal(ParticipantRemovalCause),
    VoluntaryDeparture,
}

impl AuthorizationRecheckCause {
    pub(super) const fn as_db_value(self) -> i64 {
        match self {
            Self::Legacy => 0,
            Self::VoiceConvergence => 1,
            Self::Removal(ParticipantRemovalCause::Moderation) => 2,
            Self::Removal(
                ParticipantRemovalCause::AuthorizationRevoked
                | ParticipantRemovalCause::ObservedRevokedCredential,
            ) => 3,
            Self::VoluntaryDeparture => 4,
        }
    }

    pub(super) const fn from_db_value(value: i64) -> Option<Self> {
        match value {
            0 => Some(Self::Legacy),
            1 => Some(Self::VoiceConvergence),
            2 => Some(Self::Removal(ParticipantRemovalCause::Moderation)),
            3 => Some(Self::Removal(ParticipantRemovalCause::AuthorizationRevoked)),
            4 => Some(Self::VoluntaryDeparture),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TeardownTarget {
    Participant {
        identity: FullJid,
        participant_sid: Option<ParticipantSid>,
    },
    /// The same guarded participant teardown, with explicit provenance.
    RemovedParticipant {
        identity: FullJid,
        participant_sid: Option<ParticipantSid>,
        cause: ParticipantRemovalCause,
    },
    /// Retire one exact media incarnation without touching a successor's
    /// signaling identity. The cause distinguishes an authorized displacement
    /// from a confirmed voluntary departure. A captured SID or the intent's
    /// occupant generation fences provider execution; later ownership
    /// changes do not discard it.
    DisplacedParticipant {
        identity: FullJid,
        participant_sid: Option<ParticipantSid>,
        cause: RetirementCause,
    },
    /// A membership or call-advertisement change could not reach its bound
    /// provider. Re-evaluate current authorization on the room owner before
    /// touching media; the historical delta alone is not eviction evidence.
    MucAuthorizationRecheck {
        room_jid: BareJid,
        identity: FullJid,
        cause: AuthorizationRecheckCause,
    },
    Room,
    MujiPresenceClear {
        room_jid: BareJid,
        departed: FullJid,
        /// `None` is reserved for producers such as the sans-IO Muji
        /// relay fallback, which cannot observe the participant
        /// incarnation SID but still must persist the XEP-0272 leave.
        participant_sid: Option<ParticipantSid>,
    },
    /// The SFU has already removed its ghost registration. Retry only the
    /// actor advertisement cleanup, never participant/token bookkeeping.
    MujiPresenceClearOnly {
        room_jid: BareJid,
        departed: FullJid,
    },
    MujiRoomSweep {
        room_jid: BareJid,
        /// A later admission may reuse the media room after the finish
        /// observation. The sweep must not end that refreshed binding.
        expected_admission_ms: Option<i64>,
    },
    /// Completion-only retry of the call-thread "ended" broadcast
    /// (#1612 review round 8): the Muji presence clear already
    /// succeeded on the ordinary MUC path, so replaying a destructive
    /// `MujiPresenceClear` could clobber a quick rejoin. This target
    /// only re-runs `maybe_broadcast_call_thread_ended`, which is
    /// idempotent and a no-op once the thread has ended.
    CallThreadEndRetry {
        room_jid: BareJid,
        /// The exact thread whose completion failed. The drain verifies
        /// it against the room's live `ActiveCallThread` and, when the
        /// live entry is gone (restart) or replaced (newer call),
        /// completes the FAILED thread from this persisted payload
        /// instead of acknowledging an absent entry or touching the
        /// replacement (#1612 review rounds 10-11).
        thread_id: waddle_xmpp_core::mam::ThreadId,
        /// The anchor message's XEP-0359 origin-id, needed to fasten
        /// the reconstructed `<call-thread-ended/>` record.
        anchor_origin_id: waddle_xmpp_core::xep0359::OriginId,
        /// When the failed thread's call started; the ended summary's
        /// duration is derived from it.
        started: chrono::DateTime<chrono::Utc>,
        /// When the call actually ended (captured when the completion
        /// first failed). Every retry reuses this instant, so an outage
        /// between failure and drain cannot inflate the reported
        /// duration (#1612 review round 12).
        ended: chrono::DateTime<chrono::Utc>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallTeardownIntent {
    pub call_id: CallId,
    /// Durable incarnation of this call; absent only for legacy work.
    pub binding_id: Option<CallBindingId>,
    pub target: TeardownTarget,
    /// `None` is reserved for producers such as cross-node Muji fallback
    /// which cannot observe the room incarnation. Such intents are guarded
    /// only by a SID when one is present.
    pub generation: Option<CallGeneration>,
    pub occupant: Option<OccupancySessionGeneration>,
    /// Policy for a registration restored WITHOUT a generation when
    /// `occupant` is `Some` (#1703): `TearDown` only for an intent produced by
    /// a confirmed departure (room actor removed the session, or the live
    /// connection asked); `Keep` otherwise. Persisted so a retry after a
    /// restart keeps the producer's authority.
    pub unbound_occupant: waddle_sfu::UnboundOccupantPolicy,
    pub room_sid: Option<RoomSid>,
    /// The signaling session (Jingle sid) whose terminate produced this
    /// intent (#1608, PR #1626 review). At drain time a participant
    /// registration bound to a DIFFERENT session proves the intent was
    /// superseded by a rejoin — directly, with no clock comparison —
    /// and the intent is skipped. `None` = the producer had no session
    /// evidence (webhooks, sweeps, janitors); such intents keep the
    /// timestamp-fence-only behavior.
    pub session: Option<SessionBinding>,
}

impl From<waddle_sfu::CallTeardownIntentLite> for CallTeardownIntent {
    fn from(intent: waddle_sfu::CallTeardownIntentLite) -> Self {
        let target = match intent.target {
            waddle_sfu::TeardownTargetLite::Participant {
                identity,
                participant_sid,
            } => TeardownTarget::Participant {
                identity: identity.as_jid().clone(),
                participant_sid,
            },
            waddle_sfu::TeardownTargetLite::RemovedParticipant {
                identity,
                participant_sid,
                cause,
            } => TeardownTarget::RemovedParticipant {
                identity: identity.as_jid().clone(),
                participant_sid,
                cause,
            },
            waddle_sfu::TeardownTargetLite::DisplacedParticipant {
                identity,
                participant_sid,
            } => TeardownTarget::DisplacedParticipant {
                identity: identity.as_jid().clone(),
                participant_sid,
                cause: RetirementCause::Displaced,
            },
            waddle_sfu::TeardownTargetLite::Room => TeardownTarget::Room,
        };
        Self {
            call_id: intent.call_id,
            binding_id: intent.binding_id,
            target,
            generation: intent.generation,
            occupant: intent.occupant_session,
            unbound_occupant: intent.unbound_occupant,
            room_sid: intent.room_sid,
            session: intent.session,
        }
    }
}

impl CallTeardownIntent {
    /// Provider-confirmed terminal bindings can owe only actor advertisement
    /// cleanup. Preserve their optional observed SID and admission marker:
    /// even an unobserved admission can leave a Muji advertisement before
    /// any media connects. This intent never guesses a provider.
    pub(crate) fn terminal_room_sweep(binding: &crate::call_binding::CallBinding) -> Option<Self> {
        let waddle_sfu::CallRoomOwner::MucRoom(room_jid) =
            waddle_sfu::CallRoomOwner::parse(binding.call_id.as_str())?
        else {
            return None;
        };
        Some(Self {
            call_id: binding.call_id.clone(),
            binding_id: Some(binding.id),
            target: TeardownTarget::MujiRoomSweep {
                room_jid,
                expected_admission_ms: Some(binding.last_admitted_at_ms),
            },
            generation: None,
            occupant: None,
            unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
            room_sid: binding.observed_room_sid.clone(),
            session: None,
        })
    }

    pub(super) fn validate_retirement_evidence(&self) -> Result<(), CallTeardownOutboxError> {
        if matches!(
            self.target,
            TeardownTarget::DisplacedParticipant {
                participant_sid: None,
                ..
            }
        ) && self.occupant.is_none()
        {
            return Err(CallTeardownOutboxError::InvalidTargetShape(
                "retire_displaced_participant".into(),
            ));
        }
        if matches!(
            self.target,
            TeardownTarget::RemovedParticipant {
                cause: ParticipantRemovalCause::ObservedRevokedCredential,
                ..
            }
        ) && (self.binding_id.is_none()
            || matches!(
                self.target,
                TeardownTarget::RemovedParticipant {
                    participant_sid: None,
                    ..
                }
            ))
        {
            return Err(CallTeardownOutboxError::InvalidTargetShape(
                "observed_revocation".into(),
            ));
        }
        if let TeardownTarget::MucAuthorizationRecheck { room_jid, .. } = &self.target {
            if self.call_id.as_str() != room_jid.as_str() {
                return Err(CallTeardownOutboxError::InvalidTargetShape(
                    "recheck_muc_authorization".into(),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn room_scope(&self) -> Option<BareJid> {
        match &self.target {
            TeardownTarget::MucAuthorizationRecheck { room_jid, .. } => Some(room_jid.clone()),
            TeardownTarget::MujiPresenceClear { room_jid, .. }
            | TeardownTarget::MujiPresenceClearOnly { room_jid, .. }
            | TeardownTarget::MujiRoomSweep { room_jid, .. }
            | TeardownTarget::CallThreadEndRetry { room_jid, .. } => Some(room_jid.clone()),
            TeardownTarget::Participant { .. }
            | TeardownTarget::RemovedParticipant { .. }
            | TeardownTarget::DisplacedParticipant { .. }
            | TeardownTarget::Room => {
                // Muji uses the bare room JID verbatim as CallId. Raw 1:1
                // call IDs are opaque values which do not parse as JIDs.
                self.call_id.as_str().parse().ok()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallTeardownStatus {
    Queued,
    InProgress,
    Done,
    Failed,
}

impl CallTeardownStatus {
    pub(crate) fn from_db_value(value: String) -> Result<Self, CallTeardownOutboxError> {
        match value.as_str() {
            "queued" => Ok(Self::Queued),
            "in-progress" => Ok(Self::InProgress),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            _ => Err(CallTeardownOutboxError::InvalidStatus(value)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallTeardownRetryReason {
    MujiPresenceClear,
    MujiPresenceClearOnly,
    CallThreadEnd,
    LiveKitExecutorUnavailable,
    LiveKitAdmin,
    LiveKitOccupied,
    /// Missing/ambiguous media evidence for exact retirement is retryable.
    LiveKitRetirementUncertain,
    Unknown,
}

impl CallTeardownRetryReason {
    /// Reasons whose rows are the SOLE durable recovery for their
    /// effect and whose failure cause is infrastructure unavailability.
    /// These never dead-letter on the attempt cap (#1612 review rounds
    /// 8 and 12): the guarded effects are idempotent/no-op bounded,
    /// failed rows are never replayed, and no backstop covers them —
    /// LiveKit teardowns have no MUC reconciliation for raw 1:1
    /// removals, and a call-thread completion row is the only record of
    /// the ended summary once the in-memory entry is gone. They keep
    /// retrying at the capped backoff until the dependency answers.
    pub(crate) const fn is_infrastructure_transient(self) -> bool {
        matches!(
            self,
            Self::LiveKitExecutorUnavailable
                | Self::LiveKitAdmin
                | Self::LiveKitRetirementUncertain
                | Self::CallThreadEnd
                | Self::MujiPresenceClearOnly
        )
    }

    pub(crate) const fn as_db_value(self) -> &'static str {
        match self {
            Self::MujiPresenceClear => "muji_presence_clear_retryable",
            Self::MujiPresenceClearOnly => "muji_presence_clear_only_retryable",
            Self::CallThreadEnd => "call_thread_end_retryable",
            Self::LiveKitExecutorUnavailable => "livekit_teardown_executor_unavailable",
            Self::LiveKitAdmin => "livekit_admin_retryable",
            Self::LiveKitOccupied => "livekit_room_occupied",
            Self::LiveKitRetirementUncertain => "livekit_retirement_uncertain",
            Self::Unknown => "unknown",
        }
    }

    fn from_db_value(value: &str) -> Self {
        match value {
            "muji_presence_clear_retryable" => Self::MujiPresenceClear,
            "muji_presence_clear_only_retryable" => Self::MujiPresenceClearOnly,
            "call_thread_end_retryable" => Self::CallThreadEnd,
            "livekit_teardown_executor_unavailable" => Self::LiveKitExecutorUnavailable,
            "livekit_admin_retryable" => Self::LiveKitAdmin,
            "livekit_room_occupied" => Self::LiveKitOccupied,
            "livekit_retirement_uncertain" => Self::LiveKitRetirementUncertain,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CallTeardownLastError {
    Retryable(CallTeardownRetryReason),
    RoomNeverOwned,
    ProducerNeverDrained,
    /// A legacy, unbound `MujiRoomSweep` row without its webhook room SID: the schema
    /// CHECK forbids inserting one, but `CREATE TABLE IF NOT EXISTS`
    /// does not retrofit the constraint onto pre-existing tables, so a
    /// legacy/corrupted row must dead-letter for investigation instead
    /// of silently completing without sweeping.
    MissingRoomSid,
}

impl CallTeardownLastError {
    pub(crate) fn from_db_value(value: String) -> Self {
        match value.as_str() {
            "room_never_owned" => Self::RoomNeverOwned,
            "producer_never_drained" => Self::ProducerNeverDrained,
            "missing_room_sid" => Self::MissingRoomSid,
            _ => Self::Retryable(CallTeardownRetryReason::from_db_value(value.as_str())),
        }
    }

    pub(crate) const fn as_db_value(&self) -> &'static str {
        match self {
            Self::Retryable(reason) => reason.as_db_value(),
            Self::RoomNeverOwned => "room_never_owned",
            Self::ProducerNeverDrained => "producer_never_drained",
            Self::MissingRoomSid => "missing_room_sid",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTeardownJob {
    pub intent_id: CallTeardownIntentId,
    pub intent: CallTeardownIntent,
    pub producing_node: Option<CallTeardownProducingNode>,
    pub status: CallTeardownStatus,
    pub attempt_count: i64,
    pub last_error: Option<CallTeardownLastError>,
    pub next_attempt_at_ms: Option<i64>,
    pub claim_token: Option<ClaimToken>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallTeardownRetryOutcome {
    Requeued { attempt_count: i64 },
    Failed { attempt_count: i64 },
    ClaimLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallTeardownQueueStats {
    pub queued_count: u64,
    pub oldest_queued_age_ms: u64,
}

#[derive(Debug, Error)]
pub enum CallTeardownOutboxError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    BindingSettlement(#[from] crate::call_binding::CallBindingError),
    #[error(transparent)]
    Audit(#[from] crate::audit_trail::AuditTrailError),
    #[error(transparent)]
    Sfu(#[from] SfuError),
    #[error("the owning tenant teardown outbox is unavailable")]
    OwningTenantUnavailable,
    #[error("terminal Muji claim worker stopped: {0}")]
    TerminalClaimWorkerStopped(#[source] tokio::task::JoinError),
    #[error("invalid durable call binding ID in teardown outbox: {0}")]
    InvalidBindingId(String),
    #[error("invalid full JID in call teardown outbox: {0}")]
    InvalidFullJid(String),
    #[error("invalid bare JID in call teardown outbox: {0}")]
    InvalidBareJid(String),
    #[error("call teardown outbox row has invalid status '{0}'")]
    InvalidStatus(String),
    #[error("call teardown outbox row has invalid action '{0}'")]
    InvalidAction(String),
    #[error("call teardown outbox generation is outside the supported range: {0}")]
    InvalidGeneration(i64),
    #[error("call teardown generation does not fit the database INTEGER type: {0}")]
    GenerationOverflow(u64),
    #[error("call teardown outbox row has invalid occupant generation '{0}'")]
    InvalidOccupantGeneration(String),
    #[error("invalid unbound occupant policy in outbox row: {0}")]
    InvalidUnboundOccupantPolicy(String),
    #[error("call teardown outbox row has an invalid target shape for action '{0}'")]
    InvalidTargetShape(String),
    #[error("failed to encode call teardown producing node: {0}")]
    EncodeProducingNode(serde_json::Error),
    #[error("call teardown outbox row has invalid producing node '{value}': {source}")]
    InvalidProducingNode {
        value: String,
        source: serde_json::Error,
    },
    #[error("call teardown producing node identity changed before the durable boundary")]
    ProducingNodeIdentityChanged,
}
