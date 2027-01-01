use jid::FullJid;
use waddle_sfu::{
    CallBindingId, CallGeneration, CallId, Identity, ParticipantRemovalCause, ParticipantSid,
    RoomSid, SessionBinding, UnboundOccupantPolicy,
};
use waddle_xmpp::ownership::{CurrentNodeIdentityGuard, NodeIdentity, SharedNodeIdentity};

use super::store_rows::decode_job;
use super::CallTeardownOutboxError;
use super::{
    schema, AuthorizationRecheckCause, CallTeardownIntent, CallTeardownIntentId, CallTeardownJob,
    CallTeardownProducingNode, CallTeardownQueueStats, RetirementCause, TeardownTarget,
};
use crate::audit_trail::AuditTrailStore;
use crate::call_binding::CallBinding;
use crate::db::{Database, WriteTransaction};

pub const MAX_ATTEMPTS: i64 = 20;
pub const BASE_RETRY_DELAY_MS: i64 = 5_000;
pub const MAX_RETRY_DELAY_MS: i64 = 10 * 60 * 1_000;
pub const CLAIM_TIMEOUT_MS: i64 = 5 * 60 * 1_000;
pub const FAILED_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const PRUNE_BATCH_SIZE: i64 = 128;
pub(super) const OWNERSHIP_RETRY_DELAY_MS: i64 = 15_000;

pub(super) const STATUS_QUEUED: &str = "queued";
pub(super) const STATUS_IN_PROGRESS: &str = "in-progress";
pub(super) const STATUS_DONE: &str = "done";
pub(super) const STATUS_FAILED: &str = "failed";

#[derive(Clone)]
pub struct CallTeardownOutboxStore {
    pub(super) db: Database,
    pub(super) node_identity: SharedNodeIdentity,
}

impl CallTeardownOutboxStore {
    pub async fn try_new(db: Database) -> Result<Self, CallTeardownOutboxError> {
        Self::new_with_node_identity(db, SharedNodeIdentity::new(NodeIdentity::local())).await
    }

    pub(super) async fn producing_node_guard(
        &self,
        required: bool,
    ) -> Result<Option<CurrentNodeIdentityGuard>, CallTeardownOutboxError> {
        if !required {
            return Ok(None);
        }
        let expected = self.node_identity.current();
        self.node_identity
            .guard_if_current(&expected)
            .await
            .map(Some)
            .ok_or(CallTeardownOutboxError::ProducingNodeIdentityChanged)
    }

    pub(crate) async fn guard_if_current_producer(
        &self,
        producer: &CallTeardownProducingNode,
    ) -> Option<CurrentNodeIdentityGuard> {
        self.node_identity
            .guard_if_current(producer.node_identity())
            .await
    }

    pub async fn enqueue(
        &self,
        intent: CallTeardownIntent,
    ) -> Result<CallTeardownIntentId, CallTeardownOutboxError> {
        self.enqueue_at(intent, crate::time::now_ms()).await
    }

    /// Atomically persist a related set of teardown effects. Muji owner
    /// cleanup uses this so the presence clear cannot be lost while only the
    /// participant removal survives a partial write.
    pub async fn enqueue_batch(
        &self,
        intents: &[CallTeardownIntent],
    ) -> Result<Vec<CallTeardownIntentId>, CallTeardownOutboxError> {
        self.enqueue_guarded_batch(intents, None).await
    }

    pub(super) async fn enqueue_guarded_batch(
        &self,
        intents: &[CallTeardownIntent],
        request: Option<waddle_sfu::HangupRequest>,
    ) -> Result<Vec<CallTeardownIntentId>, CallTeardownOutboxError> {
        let now_ms = crate::time::now_ms();
        let producing_node_guard = self
            .producing_node_guard(intents.iter().any(|intent| intent.room_scope().is_none()))
            .await?;
        let intents = intents.to_vec();
        let producing_nodes = intents
            .iter()
            .map(|intent| Self::encode_producing_node(intent, producing_node_guard.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let intent_ids = self
            .db
            .write(move |tx| {
                // A refresh may have committed since the hangup was staged,
                // including while a previous insert was being retried. Do not
                // enqueue any part of a superseded departure.
                if request.is_some_and(|request| request.superseded()) {
                    return Ok(Vec::new());
                }
                intents
                    .iter()
                    .zip(producing_nodes)
                    .map(|(intent, producing_node)| {
                        Self::insert_in_tx(tx, intent, now_ms, producing_node)
                    })
                    .collect::<Result<Vec<_>, CallTeardownOutboxError>>()
            })
            .await?;
        drop(producing_node_guard);
        Ok(intent_ids)
    }

    /// A new credential for this exact room session supersedes previous
    /// voluntary hangups, including jobs a drainer selected before it could
    /// reserve the provider. Provider reservations check live job status.
    /// Explicit removals, displacement and other sessions retain custody.
    pub(crate) fn retire_refreshed_hangups(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        occupant: waddle_xmpp_core::OccupancySessionGeneration,
        session: &SessionBinding,
    ) -> Result<(), crate::db::DatabaseError> {
        tx.execute(
            "UPDATE call_teardown_outbox SET status='done', last_error=NULL, next_attempt_at_ms=NULL, \
             claimed_at_ms=NULL, claim_token=NULL, updated_at_ms=? \
             WHERE binding_id=? AND call_id=? AND identity=? AND occupant=? AND session_binding=? \
             AND action='remove_participant' AND authorization_cause=0 AND observed_revocation=0 \
             AND generation IS NOT NULL AND status IN ('queued','in-progress')",
            crate::db_params![binding.last_admitted_at_ms, binding.id.to_string(), binding.call_id.as_str(),
                identity.as_jid().as_str(), occupant.to_string(), session.as_str()],
        )?;
        Ok(())
    }

    /// The same durable reservation used for Jingle admission must first
    /// admit the XEP-0272 advertisement. Query it inside the room actor's
    /// mailbox turn, immediately before upserting non-empty Muji.
    pub(crate) async fn terminal_muji_pending(
        &self,
        call_id: &CallId,
    ) -> Result<bool, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                crate::call_binding::TERMINAL_MUJI_PENDING_SQL,
                crate::db_params![call_id.as_str()],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Whether the next call of a room needs its starter's active
    /// advertisement: an ended call may have had the earlier ones cleared. A
    /// start that failed before its token (`CallBindingStore::end_unpublished`)
    /// cleared nothing, so it leaves the initial Jingle path open. The reaper
    /// can end a call with the same marker, but owes a sweep; its row outlasts
    /// any request the sweep could have overtaken.
    pub(crate) async fn successor_must_advertise(
        &self,
        call_id: &CallId,
    ) -> Result<bool, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                "SELECT 1 FROM call_sfu_bindings AS ended \
                 WHERE ended.call_id=? AND ended.ended_at_ms IS NOT NULL \
                   AND NOT (ended.end_reason='cancelled' \
                     AND ended.last_admitted_at_ms=ended.started_at_ms \
                     AND ended.binding_id NOT IN (SELECT sweep.binding_id \
                       FROM call_teardown_outbox AS sweep \
                       WHERE sweep.call_id=? AND sweep.action='muji_room_sweep' \
                         AND sweep.binding_id IS NOT NULL)) LIMIT 1",
                crate::db_params![call_id.as_str(), call_id.as_str()],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Append pure actor cleanup inside the same owning-tenant terminal
    /// transaction. The durable binding and the owed advertisement cleanup
    /// commit together, including forced drains where no webhook arrives.
    pub(crate) fn append_terminal_muji_sweep(
        tx: &mut crate::db::WriteTransaction<'_, '_>,
        binding: &crate::call_binding::CallBinding,
        now_ms: i64,
    ) -> Result<(), CallTeardownOutboxError> {
        let Some(intent) = CallTeardownIntent::terminal_room_sweep(binding) else {
            return Ok(());
        };
        let mut existing = tx.query(
            "SELECT 1 FROM call_teardown_outbox WHERE call_id=? AND binding_id=? AND action='muji_room_sweep' AND expected_admission_ms=? AND room_sid IS ? AND status IN (?,?) LIMIT 1",
            crate::db_params![binding.call_id.as_str(), binding.id.as_uuid().to_string(), binding.last_admitted_at_ms,
                intent.room_sid.as_ref().map(RoomSid::as_str), STATUS_QUEUED, STATUS_IN_PROGRESS],
        )?;
        let already_owed = existing.next_row().is_some();
        drop(existing);
        if !already_owed {
            Self::insert_in_tx(tx, &intent, now_ms, None)?;
        }
        Ok(())
    }

    /// Authenticated SID evidence makes this removal portable across nodes.
    pub(crate) fn append_observed_revocation(
        tx: &mut WriteTransaction<'_, '_>,
        binding: &CallBinding,
        identity: &Identity,
        room_sid: &RoomSid,
        participant_sid: &ParticipantSid,
        now_ms: i64,
    ) -> Result<(), CallTeardownOutboxError> {
        let cause = ParticipantRemovalCause::ObservedRevokedCredential;
        let mut existing = tx.query(
            "SELECT 1 FROM call_teardown_outbox \
             WHERE call_id = ? AND binding_id = ? AND action = 'remove_participant' \
               AND identity = ? AND participant_sid = ? \
               AND observed_revocation = 1 AND status IN (?, ?) LIMIT 1",
            crate::db_params![
                binding.call_id.as_str(),
                binding.id.to_string(),
                identity.as_livekit_identity(),
                participant_sid.as_str(),
                STATUS_QUEUED,
                STATUS_IN_PROGRESS,
            ],
        )?;
        let already_owed = existing.next_row().is_some();
        drop(existing);
        if !already_owed {
            Self::insert_in_tx(
                tx,
                &CallTeardownIntent {
                    call_id: binding.call_id.clone(),
                    binding_id: Some(binding.id),
                    target: TeardownTarget::RemovedParticipant {
                        identity: identity.as_jid().clone(),
                        participant_sid: Some(participant_sid.clone()),
                        cause,
                    },
                    generation: None,
                    occupant: None,
                    unbound_occupant: UnboundOccupantPolicy::Keep,
                    room_sid: Some(room_sid.clone()),
                    session: None,
                },
                now_ms,
                None,
            )?;
        }
        Ok(())
    }

    fn insert_in_tx(
        tx: &mut crate::db::WriteTransaction<'_, '_>,
        intent: &CallTeardownIntent,
        now_ms: i64,
        producing_node: Option<String>,
    ) -> Result<CallTeardownIntentId, CallTeardownOutboxError> {
        intent.validate_retirement_evidence()?;
        let intent_id = CallTeardownIntentId::new();
        let encoded = encode_target(&intent.target);
        let generation = encode_generation(intent.generation)?;
        tx
                .execute(
                    "INSERT INTO call_teardown_outbox (\
                        intent_id, call_id, identity, room_jid, action, generation, occupant, \
                        room_sid, participant_sid, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, \
                        next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms, session_binding, unbound_occupant, binding_id, expected_admission_ms, retirement_cause, authorization_cause, observed_revocation\
                     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL, ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    crate::db_params![
                        intent_id.as_str(),
                        intent.call_id.as_str(),
                        encoded.identity,
                        encoded.room_jid,
                        encoded.action,
                        generation,
                        intent.occupant.map(|occupant| occupant.to_string()),
                        intent.room_sid.as_ref().map(RoomSid::as_str),
                        encoded.participant_sid,
                        encoded.thread_id,
                        encoded.anchor_origin_id,
                        encoded.thread_started_at_ms,
                        encoded.thread_ended_at_ms,
                        producing_node,
                        STATUS_QUEUED,
                        now_ms,
                        now_ms,
                        now_ms,
                        intent.session.as_ref().map(SessionBinding::as_str),
                        unbound_occupant_db_value(intent.unbound_occupant),
                    intent.binding_id.map(|id| id.as_uuid().to_string()),
                    encoded.expected_admission_ms,
                    encoded.retirement_cause,
                    encoded.authorization_cause,
                    encoded.observed_revocation,
                    ],
                )?;
        Ok(intent_id)
    }

    pub(super) async fn enqueue_at(
        &self,
        intent: CallTeardownIntent,
        now_ms: i64,
    ) -> Result<CallTeardownIntentId, CallTeardownOutboxError> {
        intent.validate_retirement_evidence()?;
        let producing_node_guard = self
            .producing_node_guard(intent.room_scope().is_none())
            .await?;
        let intent_id = CallTeardownIntentId::new();
        let encoded = encode_target(&intent.target);
        let generation = encode_generation(intent.generation)?;
        let producing_node = Self::encode_producing_node(&intent, producing_node_guard.as_ref())?;
        let connection = self.db.guard().await?;
        // Dedupe queued work (#1449 review N2): the relay-failure
        // fallback and the subsequent local presence-clear both enqueue
        // for the same departure, and the drained effects are
        // idempotent, so an identical still-queued intent makes a new
        // row pure noise. A racing duplicate insert is harmless.
        // Null-safe equality is spelled per driver: the host SQLite may
        // predate `IS NOT DISTINCT FROM` (3.39), so SQLite uses `IS`.
        let ns = crate::db::null_safe_eq();
        let mut existing = connection
            .query(
                &format!(
                    "SELECT intent_id FROM call_teardown_outbox \
                     WHERE status = ? AND call_id = ? AND action = ? \
                       AND identity {ns} ? \
                       AND room_jid {ns} ? \
                       AND generation {ns} ? \
                       AND occupant {ns} ? \
                       AND room_sid {ns} ? \
                       AND participant_sid {ns} ? \
                       AND thread_id {ns} ? \
                       AND anchor_origin_id {ns} ? \
                       AND thread_started_at_ms {ns} ? \
                       AND thread_ended_at_ms {ns} ? \
                       AND producing_node {ns} ? \
                       AND session_binding {ns} ? \
                       AND unbound_occupant = ? \
                       AND binding_id {ns} ? \
                       AND expected_admission_ms {ns} ? \
                       AND retirement_cause = ? \
                       AND authorization_cause = ? AND observed_revocation = ? \
                     LIMIT 1"
                ),
                crate::db_params![
                    STATUS_QUEUED,
                    intent.call_id.as_str(),
                    encoded.action,
                    encoded.identity.clone(),
                    encoded.room_jid.clone(),
                    generation,
                    intent.occupant.map(|occupant| occupant.to_string()),
                    intent.room_sid.as_ref().map(RoomSid::as_str),
                    encoded.participant_sid,
                    encoded.thread_id,
                    encoded.anchor_origin_id,
                    encoded.thread_started_at_ms,
                    encoded.thread_ended_at_ms,
                    producing_node.clone(),
                    intent.session.as_ref().map(SessionBinding::as_str),
                    unbound_occupant_db_value(intent.unbound_occupant),
                    intent.binding_id.map(|id| id.as_uuid().to_string()),
                    encoded.expected_admission_ms,
                    encoded.retirement_cause,
                    encoded.authorization_cause,
                    encoded.observed_revocation,
                ],
            )
            .await?;
        if let Some(row) = existing.next().await? {
            let existing_id = row.get::<String>(0)?;
            return Ok(CallTeardownIntentId::from_stored(existing_id));
        }
        connection
            .execute(
                "INSERT INTO call_teardown_outbox (\
                    intent_id, call_id, identity, room_jid, action, generation, occupant, \
                    room_sid, participant_sid, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, \
                    next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms, session_binding, unbound_occupant, binding_id, expected_admission_ms, retirement_cause, authorization_cause, observed_revocation\
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL, ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                crate::db_params![
                    intent_id.as_str(),
                    intent.call_id.as_str(),
                    encoded.identity,
                    encoded.room_jid,
                    encoded.action,
                    generation,
                    intent.occupant.map(|occupant| occupant.to_string()),
                    intent.room_sid.as_ref().map(RoomSid::as_str),
                    encoded.participant_sid,
                    encoded.thread_id,
                    encoded.anchor_origin_id,
                    encoded.thread_started_at_ms,
                    encoded.thread_ended_at_ms,
                    producing_node,
                    STATUS_QUEUED,
                    now_ms,
                    now_ms,
                    now_ms,
                    intent.session.as_ref().map(SessionBinding::as_str),
                    unbound_occupant_db_value(intent.unbound_occupant),
                    intent.binding_id.map(|id| id.as_uuid().to_string()),
                    encoded.expected_admission_ms,
                    encoded.retirement_cause,
                    encoded.authorization_cause,
                    encoded.observed_revocation,
                ],
            )
            .await?;
        drop(producing_node_guard);
        Ok(intent_id)
    }

    fn encode_producing_node(
        intent: &CallTeardownIntent,
        guard: Option<&CurrentNodeIdentityGuard>,
    ) -> Result<Option<String>, CallTeardownOutboxError> {
        intent
            .room_scope()
            .is_none()
            .then(|| {
                let guard = guard.ok_or(CallTeardownOutboxError::ProducingNodeIdentityChanged)?;
                CallTeardownProducingNode::from_node_identity(guard.identity().clone())
                    .as_db_value()
            })
            .transpose()
    }

    /// Whether a room-scoped participant removal still depends on its
    /// XEP-0272 presence clear. Both queued and claimed rows count: a
    /// participant selected earlier in the same batch must wait until the
    /// presence-clear terminal write commits.
    pub(crate) async fn has_pending_muji_presence_clear(
        &self,
        call_id: &CallId,
        binding_id: Option<CallBindingId>,
        departed: &FullJid,
    ) -> Result<bool, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                &format!(
                    "SELECT 1 FROM call_teardown_outbox \
                 WHERE call_id = ? AND identity = ? AND action = ? \
                   AND binding_id {} ? AND status IN (?, ?) LIMIT 1",
                    crate::db::null_safe_eq()
                ),
                crate::db_params![
                    call_id.as_str(),
                    departed.to_string(),
                    "muji_presence_clear",
                    binding_id.map(|id| id.as_uuid().to_string()),
                    STATUS_QUEUED,
                    STATUS_IN_PROGRESS,
                ],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    pub async fn queue_stats(&self) -> Result<CallTeardownQueueStats, CallTeardownOutboxError> {
        self.queue_stats_at(crate::time::now_ms()).await
    }

    async fn queue_stats_at(
        &self,
        now_ms: i64,
    ) -> Result<CallTeardownQueueStats, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                "SELECT COUNT(*), MIN(created_at_ms) FROM call_teardown_outbox WHERE status = ?",
                crate::db_params![STATUS_QUEUED],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(CallTeardownQueueStats::default());
        };
        let queued_count = u64::try_from(row.get::<i64>(0)?).unwrap_or_default();
        let oldest_created_at_ms = row.get::<Option<i64>>(1)?;
        let oldest_queued_age_ms = oldest_created_at_ms
            .map(|created_at_ms| now_ms.saturating_sub(created_at_ms))
            .and_then(|age| u64::try_from(age).ok())
            .unwrap_or_default();
        Ok(CallTeardownQueueStats {
            queued_count,
            oldest_queued_age_ms,
        })
    }

    pub async fn prune_failed(&self) -> Result<u64, CallTeardownOutboxError> {
        self.prune_failed_at(crate::time::now_ms()).await
    }

    pub(super) async fn prune_failed_at(
        &self,
        now_ms: i64,
    ) -> Result<u64, CallTeardownOutboxError> {
        let prune_before_ms = now_ms.saturating_sub(FAILED_RETENTION_MS);
        self.db
            .write(move |tx| {
        // A terminal (or previously removed) queue row may still own an
        // uncertain provider reservation. Only after its conservative
        // settlement deadline can this bounded janitor release it and its
        // exact marker. Never require the failed job to execute again.
        let settled_candidates = {
            let mut rows = tx.query(
                "SELECT b.binding_id,b.provider_operation_key FROM call_sfu_bindings b \
                 WHERE b.ended_at_ms IS NULL AND b.provider_operation_token IS NOT NULL \
                   AND b.provider_operation_key <> 'drain' AND b.provider_retry_after_ms<=? \
                   AND NOT EXISTS (SELECT 1 FROM call_teardown_outbox j WHERE j.intent_id=b.provider_operation_key AND j.binding_id=b.binding_id AND j.call_id=b.call_id AND j.status IN (?,?)) \
                 ORDER BY b.provider_retry_after_ms,b.binding_id LIMIT ?",
                crate::db_params![now_ms, STATUS_QUEUED, STATUS_IN_PROGRESS, PRUNE_BATCH_SIZE],
            )?;
            let mut candidates = Vec::new();
            while let Some(row) = rows.next_row() {
                let raw: String = row.get(0)?;
                let binding_id = uuid::Uuid::parse_str(&raw)
                    .map(CallBindingId::from_uuid)
                    .map_err(|_| CallTeardownOutboxError::InvalidBindingId(raw))?;
                candidates.push((binding_id, CallTeardownIntentId::from_stored(row.get(1)?)));
            }
            candidates
        };
        for (binding_id, intent_id) in settled_candidates {
            Self::settle_exact_operation(tx, binding_id, &intent_id, now_ms)?;
        }

        // Heal old markers even if their queue row was previously pruned.
        // The model refuses clearing a live exact reservation.
        let orphan_bindings = {
            let mut rows = tx.query(
                "SELECT DISTINCT p.binding_id FROM call_audit_participants p \
                 WHERE p.removal_intent_id IS NOT NULL AND p.departed=0 \
                   AND NOT EXISTS (SELECT 1 FROM call_sfu_bindings b WHERE b.binding_id=p.binding_id AND b.ended_at_ms IS NULL AND b.provider_operation_token IS NOT NULL AND b.provider_operation_key=p.removal_intent_id AND b.provider_operation_identity=p.identity) \
                 ORDER BY p.binding_id LIMIT ?",
                crate::db_params![PRUNE_BATCH_SIZE],
            )?;
            let mut candidates = Vec::new();
            while let Some(row) = rows.next_row() {
                let raw: String = row.get(0)?;
                candidates.push(
                    uuid::Uuid::parse_str(&raw)
                        .map(CallBindingId::from_uuid)
                        .map_err(|_| CallTeardownOutboxError::InvalidBindingId(raw))?,
                );
            }
            candidates
        };
        for binding_id in orphan_bindings {
            AuditTrailStore::clear_unowned_participant_removals(tx, binding_id)?;
        }

        let deleted = tx
            .execute(
                "DELETE FROM call_teardown_outbox WHERE intent_id IN (\
                    SELECT j.intent_id FROM call_teardown_outbox j \
                    WHERE j.status IN (?, ?) AND j.updated_at_ms < ? \
                      AND NOT EXISTS (SELECT 1 FROM call_sfu_bindings b WHERE b.binding_id=j.binding_id AND b.provider_operation_key=j.intent_id AND b.provider_operation_token IS NOT NULL) \
                      AND NOT EXISTS (SELECT 1 FROM call_audit_participants p WHERE p.binding_id=j.binding_id AND p.removal_intent_id=j.intent_id) \
                    ORDER BY j.updated_at_ms ASC, j.intent_id ASC LIMIT ?\
                 )",
                crate::db_params![
                    STATUS_DONE,
                    STATUS_FAILED,
                    prune_before_ms,
                    PRUNE_BATCH_SIZE
                ],
            )?;
                Ok(deleted)
            })
            .await
    }

    pub async fn find(
        &self,
        intent_id: &CallTeardownIntentId,
    ) -> Result<Option<CallTeardownJob>, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        let mut rows = connection
            .query(
                &format!("{} WHERE intent_id = ?", select_columns()),
                crate::db_params![intent_id.as_str()],
            )
            .await?;
        rows.next().await?.map(|row| decode_job(&row)).transpose()
    }

    /// An authorization recheck may have been queued while even the durable
    /// binding lookup was unavailable. Its first successful read pins the
    /// exact incumbent to the claimed row before any provider operation can
    /// reserve it. A retry never re-targets an already-pinned incarnation.
    pub(super) async fn pin_recheck_binding(
        &self,
        job: &CallTeardownJob,
        binding_id: CallBindingId,
    ) -> Result<bool, CallTeardownOutboxError> {
        let connection = self.db.guard().await?;
        Ok(connection.execute(
            "UPDATE call_teardown_outbox SET binding_id = ? WHERE intent_id = ? AND status = ? AND claim_token = ? AND action = 'recheck_muc_authorization' AND binding_id IS NULL",
            crate::db_params![
                binding_id.as_uuid().to_string(), job.intent_id.as_str(), STATUS_IN_PROGRESS,
                job.claim_token.as_ref().map(|token| token.as_str())
            ],
        ).await? == 1)
    }

    /// Wrap a tenant database whose schema is the consolidated baseline
    /// (ADR-0022): no schema DDL runs.
    pub fn from_baseline_database(
        db: Database,
        node_identity: SharedNodeIdentity,
    ) -> Result<Self, CallTeardownOutboxError> {
        if !db.schema_is_baseline() {
            return Err(CallTeardownOutboxError::Database(
                crate::db::DatabaseError::QueryFailed(
                    "the call teardown outbox needs a baseline-schema tenant database".to_string(),
                ),
            ));
        }
        Ok(Self { db, node_identity })
    }

    pub async fn new_with_node_identity(
        db: Database,
        node_identity: SharedNodeIdentity,
    ) -> Result<Self, CallTeardownOutboxError> {
        schema::initialize(&db).await?;
        Ok(Self { db, node_identity })
    }
}

fn encode_generation(
    generation: Option<CallGeneration>,
) -> Result<Option<i64>, CallTeardownOutboxError> {
    generation
        .map(|value| {
            if value.as_u64() == 0 {
                return Err(CallTeardownOutboxError::InvalidGeneration(0));
            }
            i64::try_from(value.as_u64())
                .map_err(|_| CallTeardownOutboxError::GenerationOverflow(value.as_u64()))
        })
        .transpose()
}

pub fn retry_delay_ms(attempt_count: i64) -> i64 {
    let exponent = (attempt_count - 1).clamp(0, 10) as u32;
    BASE_RETRY_DELAY_MS
        .saturating_mul(2_i64.saturating_pow(exponent))
        .min(MAX_RETRY_DELAY_MS)
}

/// Storage form of [`waddle_sfu::UnboundOccupantPolicy`] (`teardown` /
/// `keep`); parsed back typed in `store_rows`.
pub(super) fn unbound_occupant_db_value(policy: waddle_sfu::UnboundOccupantPolicy) -> &'static str {
    match policy {
        waddle_sfu::UnboundOccupantPolicy::TearDown => "teardown",
        waddle_sfu::UnboundOccupantPolicy::Keep => "keep",
    }
}

pub(super) fn select_columns() -> &'static str {
    "SELECT intent_id, call_id, identity, room_jid, action, generation, \
            room_sid, participant_sid, producing_node, status, attempt_count, last_error, \
            next_attempt_at_ms, claim_token, created_at_ms, thread_id, anchor_origin_id, \
            thread_started_at_ms, thread_ended_at_ms, session_binding, occupant, unbound_occupant, binding_id, expected_admission_ms, retirement_cause, authorization_cause, observed_revocation \
     FROM call_teardown_outbox"
}

/// Column values for a typed target.
struct EncodedTarget<'a> {
    action: &'static str,
    identity: Option<String>,
    room_jid: Option<String>,
    participant_sid: Option<&'a str>,
    thread_id: Option<&'a str>,
    anchor_origin_id: Option<&'a str>,
    thread_started_at_ms: Option<i64>,
    thread_ended_at_ms: Option<i64>,
    expected_admission_ms: Option<i64>,
    retirement_cause: i64,
    authorization_cause: i64,
    observed_revocation: i64,
}

impl<'a> EncodedTarget<'a> {
    fn without_thread(
        action: &'static str,
        identity: Option<String>,
        room_jid: Option<String>,
        participant_sid: Option<&'a str>,
    ) -> Self {
        Self {
            action,
            identity,
            room_jid,
            participant_sid,
            thread_id: None,
            anchor_origin_id: None,
            thread_started_at_ms: None,
            thread_ended_at_ms: None,
            expected_admission_ms: None,
            retirement_cause: 0,
            authorization_cause: 0,
            observed_revocation: 0,
        }
    }
}

fn encode_target(target: &TeardownTarget) -> EncodedTarget<'_> {
    match target {
        TeardownTarget::MucAuthorizationRecheck {
            room_jid,
            identity,
            cause,
        } => EncodedTarget {
            authorization_cause: cause.as_db_value(),
            ..EncodedTarget::without_thread(
                "recheck_muc_authorization",
                Some(identity.to_string()),
                Some(room_jid.to_string()),
                None,
            )
        },
        TeardownTarget::Participant {
            identity,
            participant_sid,
        } => EncodedTarget::without_thread(
            "remove_participant",
            Some(identity.to_string()),
            None,
            participant_sid.as_ref().map(ParticipantSid::as_str),
        ),
        TeardownTarget::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => EncodedTarget {
            authorization_cause: AuthorizationRecheckCause::Removal(*cause).as_db_value(),
            observed_revocation: i64::from(
                *cause == ParticipantRemovalCause::ObservedRevokedCredential,
            ),
            ..EncodedTarget::without_thread(
                "remove_participant",
                Some(identity.to_string()),
                None,
                participant_sid.as_ref().map(ParticipantSid::as_str),
            )
        },
        TeardownTarget::DisplacedParticipant {
            identity,
            participant_sid,
            cause,
        } => EncodedTarget {
            retirement_cause: match cause {
                RetirementCause::Unattributed => 0,
                RetirementCause::Displaced => 1,
                RetirementCause::Departed => 2,
            },
            ..EncodedTarget::without_thread(
                "retire_displaced_participant",
                Some(identity.to_string()),
                None,
                participant_sid.as_ref().map(ParticipantSid::as_str),
            )
        },
        TeardownTarget::Room => EncodedTarget::without_thread("delete_room", None, None, None),
        TeardownTarget::MujiPresenceClearOnly { room_jid, departed } => {
            EncodedTarget::without_thread(
                "muji_presence_clear_only",
                Some(departed.to_string()),
                Some(room_jid.to_string()),
                None,
            )
        }
        TeardownTarget::MujiPresenceClear {
            room_jid,
            departed,
            participant_sid,
        } => EncodedTarget::without_thread(
            "muji_presence_clear",
            Some(departed.to_string()),
            Some(room_jid.to_string()),
            participant_sid.as_ref().map(ParticipantSid::as_str),
        ),
        TeardownTarget::MujiRoomSweep {
            room_jid,
            expected_admission_ms,
        } => EncodedTarget {
            expected_admission_ms: *expected_admission_ms,
            ..EncodedTarget::without_thread(
                "muji_room_sweep",
                None,
                Some(room_jid.to_string()),
                None,
            )
        },
        TeardownTarget::CallThreadEndRetry {
            room_jid,
            thread_id,
            anchor_origin_id,
            started,
            ended,
        } => EncodedTarget {
            action: "call_thread_end_retry",
            identity: None,
            room_jid: Some(room_jid.to_string()),
            participant_sid: None,
            thread_id: Some(thread_id.as_str()),
            anchor_origin_id: Some(anchor_origin_id.as_str()),
            thread_started_at_ms: Some(started.timestamp_millis()),
            thread_ended_at_ms: Some(ended.timestamp_millis()),
            expected_admission_ms: None,
            retirement_cause: 0,
            authorization_cause: 0,
            observed_revocation: 0,
        },
    }
}
