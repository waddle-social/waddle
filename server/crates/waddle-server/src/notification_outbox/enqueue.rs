//! T0 candidate persistence: idempotent inserts and counts.

use super::candidate::{
    CALL_PUSH_BURST_LIMIT, CALL_PUSH_BURST_WINDOW_SECONDS, CALL_PUSH_HOURLY_LIMIT,
    CALL_PUSH_HOURLY_WINDOW_SECONDS,
};
use super::{
    decode_candidate, BareJid, DatabaseError, NotificationCandidate,
    NotificationCandidateInsertOutcome, NotificationClass, NotificationOutboxError,
    NotificationOutboxStore, StanzaId, SuppressedReason, MISSED_CALL_WINDOW_SECONDS,
};
#[cfg(any(test, feature = "test-support"))]
use crate::db::Transaction;
use crate::db::{Row, WriteTransaction};
#[cfg(any(test, feature = "test-support"))]
use crate::ingress_substrate::EnteredTransaction;
use crate::ingress_uow::EffectDescendantRepository;
use crate::ingress_uow::IngressUowError;
use chrono::{DateTime, Utc};
use xmpp_parsers::jingle::SessionId;

impl NotificationOutboxStore {
    /// Resolve invitation evidence against the original retract receipt, including on recovery.
    /// Only the lower bound is checked: the invitation's time comes from the
    /// database clock and the receipt from this process, so an upper bound
    /// would drop a quick cancel under clock skew.
    pub(crate) async fn has_recent_call_candidate(
        &self,
        recipient: &BareJid,
        caller: &BareJid,
        session_id: &SessionId,
        receipt_at: DateTime<Utc>,
    ) -> Result<bool, NotificationOutboxError> {
        let receipt_ms = receipt_at.timestamp_millis();
        let mut rows = self
            .query(
                "SELECT 1 FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND class = ? AND call_sid = ? AND quarantined_at_ms IS NULL AND created_at_ms >= ? LIMIT 1",
                crate::db_params![
                    recipient.to_string(),
                    caller.to_string(),
                    NotificationClass::Call.as_db_value(),
                    session_id.0.clone(),
                    receipt_ms.saturating_sub(MISSED_CALL_WINDOW_SECONDS * 1_000),
                ],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Soft admission limit: concurrent preparations can observe the same history.
    /// Count all call rows, including later-suppressed or quarantined candidates.
    pub(crate) async fn call_push_rate_limited(
        &self,
        recipient: &BareJid,
        caller: &BareJid,
        own: &StanzaId,
        receipt_at: DateTime<Utc>,
    ) -> Result<bool, NotificationOutboxError> {
        let receipt_ms = receipt_at.timestamp_millis();
        let mut rows = self
            .query(
                "SELECT created_at_ms FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND class = 'call' AND stanza_id <> ? AND created_at_ms >= ? ORDER BY created_at_ms DESC LIMIT ?",
                crate::db_params![
                    recipient.to_string(),
                    caller.to_string(),
                    own.id.clone(),
                    receipt_ms.saturating_sub(CALL_PUSH_HOURLY_WINDOW_SECONDS * 1_000),
                    CALL_PUSH_HOURLY_LIMIT as i64,
                ],
            )
            .await?;
        let mut timestamps = Vec::with_capacity(CALL_PUSH_HOURLY_LIMIT);
        while let Some(row) = rows.next().await? {
            timestamps.push(row.get::<i64>(0)?);
        }
        Ok(call_push_history_rate_limited(&timestamps, receipt_ms))
    }

    pub async fn insert_candidate(
        &self,
        candidate: &NotificationCandidate,
    ) -> Result<NotificationCandidateInsertOutcome, NotificationOutboxError> {
        let candidate = candidate.clone();
        self.db
            .write(move |tx| Self::insert_candidate_in_write(tx, &candidate, crate::time::now_ms()))
            .await
            .map_err(Into::into)
    }

    /// Insert inside an interactive fixture transaction.
    #[cfg(test)]
    pub(crate) async fn insert_candidate_in_transaction(
        tx: &mut Transaction<'_>,
        candidate: &NotificationCandidate,
        created_at_ms: i64,
    ) -> Result<NotificationCandidateInsertOutcome, DatabaseError> {
        let inserted = tx
            .execute(
                INSERT_CANDIDATE_SQL,
                insert_candidate_params(candidate, created_at_ms),
            )
            .await?;
        if inserted == 0 {
            // Adopt missing scheduling identity without changing approval.
            Self::candidate_delivery_id_in_transaction(tx, candidate).await?;
            return Ok(record_coalesced(candidate));
        }
        Ok(record_created(candidate))
    }

    /// Use the caller's write closure so candidate and ingress receipts commit
    /// together. Preserve the original receipt timestamp so recovery retains
    /// outbox ordering.
    pub(crate) fn insert_candidate_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        candidate: &NotificationCandidate,
        created_at_ms: i64,
    ) -> Result<NotificationCandidateInsertOutcome, DatabaseError> {
        let inserted = tx.execute(
            INSERT_CANDIDATE_SQL,
            insert_candidate_params(candidate, created_at_ms),
        )?;
        if inserted == 0 {
            Self::candidate_delivery_id_in_write(tx, candidate)?;
            return Ok(record_coalesced(candidate));
        }
        Ok(record_created(candidate))
    }

    /// A new retract owns its own receipt while sharing the first alert's custody.
    /// Keep the incoming archive authority outside this scheduling-only resolution.
    #[cfg(test)]
    pub(crate) async fn candidate_for_lineage_in_transaction(
        tx: &mut Transaction<'_>,
        candidate: &NotificationCandidate,
    ) -> Result<NotificationCandidate, IngressUowError> {
        let Some(session_id) = missed_call_session(candidate)? else {
            return Ok(candidate.clone());
        };
        let mut rows = tx
            .query(
                CANDIDATE_FOR_LINEAGE_SQL,
                candidate_for_lineage_params(candidate, session_id),
            )
            .await
            .map_err(crate::ingress_uow::canonical_nowait_error)?;
        decode_lineage_candidate(
            rows.next()
                .await
                .map_err(crate::ingress_uow::canonical_nowait_error)?,
        )
    }

    /// Resolve the scheduling candidate inside a synchronous write closure.
    pub(crate) fn candidate_for_lineage_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        candidate: &NotificationCandidate,
    ) -> Result<NotificationCandidate, IngressUowError> {
        let Some(session_id) = missed_call_session(candidate)? else {
            return Ok(candidate.clone());
        };
        decode_lineage_candidate(tx.query_one(
            CANDIDATE_FOR_LINEAGE_SQL,
            candidate_for_lineage_params(candidate, session_id),
        )?)
    }

    /// Read the stable host identity after inserting a canonical candidate.
    /// Cross-archive aliases resolve to the same stored identity.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn candidate_delivery_id_in_transaction(
        tx: &mut Transaction<'_>,
        candidate: &NotificationCandidate,
    ) -> Result<Option<uuid::Uuid>, DatabaseError> {
        tx.execute(ADOPT_DELIVERY_ID_SQL, adopt_delivery_id_params(candidate))
            .await?;
        let mut rows = tx
            .query(READ_DELIVERY_ID_SQL, candidate_identity_params(candidate))
            .await?;
        decode_delivery_id(rows.next().await?)
    }

    /// [`Self::candidate_delivery_id_in_transaction`] inside a synchronous
    /// write closure.
    pub(crate) fn candidate_delivery_id_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        candidate: &NotificationCandidate,
    ) -> Result<Option<uuid::Uuid>, DatabaseError> {
        tx.execute(ADOPT_DELIVERY_ID_SQL, adopt_delivery_id_params(candidate))?;
        decode_delivery_id(
            tx.query_one(READ_DELIVERY_ID_SQL, candidate_identity_params(candidate))?,
        )
    }

    /// Reused, already marked pending custody must retain the exact existing
    /// approval and its live jobs, without inserting a new candidate or receipt.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn attach_existing_candidate_lineage(
        tx: &mut EnteredTransaction<'_>,
        message_key: waddle_xmpp::ingress::MessageKey,
        effect: &waddle_xmpp::ingress::IngressEffectKey,
        expected: &NotificationCandidate,
        legacy_body: Option<&str>,
    ) -> Result<bool, IngressUowError> {
        let mut rows = tx
            .query(EXISTING_CANDIDATE_SQL, existing_candidate_params(expected))
            .await
            .map_err(crate::ingress_uow::canonical_nowait_error)?;
        let row = rows
            .next()
            .await
            .map_err(crate::ingress_uow::canonical_nowait_error)?;
        match existing_candidate(row, expected, legacy_body)? {
            ExistingCandidate::Refused => return Ok(false),
            ExistingCandidate::Attach => {}
            ExistingCandidate::Outboxed(delivery) => {
                let Some(id) = delivery else { return Ok(false) };
                let mut rows = tx
                    .query(&lineage_proof_sql(), lineage_proof_params(id))
                    .await?;
                if !lineage_proof_allows(rows.next().await?)? {
                    return Ok(false);
                }
            }
        }
        Self::attach_candidate_lineage(tx, message_key, effect, expected).await?;
        Ok(true)
    }

    /// [`Self::attach_existing_candidate_lineage`] inside a synchronous write
    /// closure: the same statements in the same order, with the same refusals.
    pub(crate) fn attach_existing_candidate_lineage_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: waddle_xmpp::ingress::MessageKey,
        effect: &waddle_xmpp::ingress::IngressEffectKey,
        expected: &NotificationCandidate,
        legacy_body: Option<&str>,
    ) -> Result<bool, IngressUowError> {
        let row = tx.query_one(EXISTING_CANDIDATE_SQL, existing_candidate_params(expected))?;
        match existing_candidate(row, expected, legacy_body)? {
            ExistingCandidate::Refused => return Ok(false),
            ExistingCandidate::Attach => {}
            ExistingCandidate::Outboxed(delivery) => {
                let Some(id) = delivery else { return Ok(false) };
                let proof = tx.query_one(&lineage_proof_sql(), lineage_proof_params(id))?;
                if !lineage_proof_allows(proof)? {
                    return Ok(false);
                }
            }
        }
        Self::attach_candidate_lineage_in_write(tx, message_key, effect, expected)?;
        Ok(true)
    }

    /// Canonical candidate custody follows all live jobs even when another
    /// parent arrives after T1 coalesced/fanned out the original candidate.
    /// A settled scheduling relation remains an explicit terminal disposition.
    #[cfg(test)]
    pub(crate) async fn attach_candidate_lineage_in_transaction(
        tx: &mut EnteredTransaction<'_>,
        message_key: waddle_xmpp::ingress::MessageKey,
        effect: &waddle_xmpp::ingress::IngressEffectKey,
        candidate: &NotificationCandidate,
    ) -> Result<(), IngressUowError> {
        Self::attach_candidate_lineage(tx, message_key, effect, candidate).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn attach_candidate_lineage(
        tx: &mut EnteredTransaction<'_>,
        message_key: waddle_xmpp::ingress::MessageKey,
        effect: &waddle_xmpp::ingress::IngressEffectKey,
        candidate: &NotificationCandidate,
    ) -> Result<(), IngressUowError> {
        EffectDescendantRepository::lock_raw(tx, message_key).await?;
        if !Self::lock_unquarantined_candidate(tx, candidate).await? {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let Some(id) = Self::candidate_delivery_id_in_transaction(tx, candidate).await? else {
            return Err(IngressUowError::EffectIntentConflict);
        };
        let mut rows = tx
            .query(&lineage_state_sql(), lineage_state_params(id))
            .await?;
        let state = lineage_state(rows.next().await?)?;
        drop(rows);
        EffectDescendantRepository::attach_raw(tx, message_key, effect, id).await?;
        if !state.outboxed {
            return Ok(());
        }
        let mut rows = tx
            .query(LINEAGE_JOBS_SQL, crate::db_params![id.to_string()])
            .await?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next().await? {
            jobs.push(lineage_job(&row)?);
        }
        for job in jobs {
            EffectDescendantRepository::copy_raw(tx, id, job).await?;
        }
        if state.settles_history() {
            EffectDescendantRepository::settle_all_raw(tx, id, chrono::Utc::now()).await?;
        }
        Ok(())
    }

    /// [`Self::attach_candidate_lineage`] inside a synchronous write closure:
    /// the same statements in the same order, with the same refusals.
    pub(crate) fn attach_candidate_lineage_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        message_key: waddle_xmpp::ingress::MessageKey,
        effect: &waddle_xmpp::ingress::IngressEffectKey,
        candidate: &NotificationCandidate,
    ) -> Result<(), IngressUowError> {
        EffectDescendantRepository::lock_raw_in_write(tx, message_key)?;
        if !Self::lock_unquarantined_candidate_in_write(tx, candidate)? {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let Some(id) = Self::candidate_delivery_id_in_write(tx, candidate)? else {
            return Err(IngressUowError::EffectIntentConflict);
        };
        let state = lineage_state(tx.query_one(&lineage_state_sql(), lineage_state_params(id))?)?;
        EffectDescendantRepository::attach_raw_in_write(tx, message_key, effect, id)?;
        if !state.outboxed {
            return Ok(());
        }
        let mut rows = tx.query(LINEAGE_JOBS_SQL, crate::db_params![id.to_string()])?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next_row() {
            jobs.push(lineage_job(&row)?);
        }
        for job in jobs {
            EffectDescendantRepository::copy_raw_in_write(tx, id, job)?;
        }
        if state.settles_history() {
            EffectDescendantRepository::settle_all_raw_in_write(tx, id, chrono::Utc::now())?;
        }
        Ok(())
    }

    /// Caller holds its canonical parent first; retain the candidate lock through
    /// ancestry mutation so another parent cannot quarantine between check/write.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) async fn lock_unquarantined_candidate(
        tx: &mut Transaction<'_>,
        candidate: &NotificationCandidate,
    ) -> Result<bool, IngressUowError> {
        let mut rows = tx
            .query(LOCK_CANDIDATE_SQL, candidate_identity_params(candidate))
            .await
            .map_err(crate::ingress_uow::canonical_nowait_error)?;
        unquarantined(
            rows.next()
                .await
                .map_err(crate::ingress_uow::canonical_nowait_error)?,
        )
    }

    /// [`Self::lock_unquarantined_candidate`] inside a synchronous write
    /// closure.
    pub(crate) fn lock_unquarantined_candidate_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        candidate: &NotificationCandidate,
    ) -> Result<bool, IngressUowError> {
        unquarantined(tx.query_one(LOCK_CANDIDATE_SQL, candidate_identity_params(candidate))?)
    }

    /// Test/diagnostic helper: total count of `notification_candidates`
    /// rows, including ones already marked outboxed.
    ///
    /// Compliance regression tests use this to assert that a
    /// T0-suppressed XEP-0492 outcome persists *no* row at all
    /// (`count_all_candidates == 0`), distinct from the older
    /// "row exists, marked outboxed without a job" shape.
    pub async fn count_all_candidates(&self) -> Result<i64, NotificationOutboxError> {
        let mut rows = self
            .query("SELECT COUNT(*) FROM notification_candidates", ())
            .await?;
        // `COUNT(*)` is guaranteed to return exactly one row on every
        // SQL backend; an empty result here would mean a corrupted
        // driver. Default to 0 fail-loud-via-row-decode instead of
        // panicking.
        let Some(row) = rows.next().await? else {
            return Ok(0);
        };
        Ok(row.get::<i64>(0)?)
    }
}

/// The query supplies at most the hourly limit of rows within its lower bound.
/// No upper bound: database and receipt clocks can differ.
fn call_push_history_rate_limited(timestamps: &[i64], receipt_ms: i64) -> bool {
    timestamps.len() >= CALL_PUSH_HOURLY_LIMIT
        || timestamps
            .iter()
            .filter(|&&created_at| {
                created_at >= receipt_ms.saturating_sub(CALL_PUSH_BURST_WINDOW_SECONDS * 1_000)
            })
            .count()
            >= CALL_PUSH_BURST_LIMIT
}

const EXISTING_CANDIDATE_SQL: &str = "SELECT recipient_bare_jid,conversation_jid,sender_jid,thread_id,stanza_id_by,stanza_id,class,reason,policy_error_count,noping,no_store,no_permanent_store,last_message_body,reaction,delivery_id,call_sid,call_video,suppressed_reason,outboxed_at_ms FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND thread_id = ? AND stanza_id = ? AND class = ? AND quarantined_at_ms IS NULL";

fn existing_candidate_params(expected: &NotificationCandidate) -> Vec<crate::db::Value> {
    crate::db_params![
        expected.recipient_bare_jid.to_string(),
        expected.conversation_jid.to_string(),
        expected.thread_id.as_str(),
        expected.archive_stanza_id.id.clone(),
        expected.class.as_db_value(),
    ]
}

/// How a stored candidate row relates to the candidate custody expects.
enum ExistingCandidate {
    /// No row, or one whose admitted approval differs.
    Refused,
    /// The row agrees; its lineage can be attached at once.
    Attach,
    /// The row agrees and is outboxed without suppression: its lineage may be
    /// attached only after the proof, which needs the stored delivery id.
    Outboxed(Option<uuid::Uuid>),
}

fn existing_candidate(
    row: Option<Row>,
    expected: &NotificationCandidate,
    legacy_body: Option<&str>,
) -> Result<ExistingCandidate, IngressUowError> {
    let Some(row) = row else {
        return Ok(ExistingCandidate::Refused);
    };
    let mut stored = decode_candidate(&row).map_err(|_| IngressUowError::EffectIntentConflict)?;
    let suppression = row.get::<Option<String>>(17)?;
    if let Some(reason) = &suppression {
        SuppressedReason::from_db_value(reason)
            .map_err(|_| IngressUowError::EffectIntentConflict)?;
    }
    let delivery = stored.delivery_id;
    let outboxed = row.get::<Option<i64>>(18)?.is_some();
    // Scheduling counters/identity may evolve; admitted intrinsic approval
    // (including exact archive pointer) must still agree completely.
    stored.delivery_id = expected.delivery_id;
    stored.policy_error_count = expected.policy_error_count;
    // Candidates saved before fallback removal carried the original body.
    // Accept that exact canonical snapshot for existing custody only.
    // Remove legacy_body once no candidate rows from before #2860 can remain.
    if &stored != expected
        && stored
            != expected
                .clone()
                .with_last_message_body(legacy_body.map(str::to_owned))
    {
        return Ok(ExistingCandidate::Refused);
    }
    Ok(if outboxed && suppression.is_none() {
        ExistingCandidate::Outboxed(delivery)
    } else {
        ExistingCandidate::Attach
    })
}

/// Outboxed alone never discharges legacy unknown fanout. A live candidate
/// bridge, or absent lineage, retains the original route.
fn lineage_proof_sql() -> String {
    let pending = pending_descendant_sql();
    format!("SELECT {pending}, EXISTS(SELECT 1 FROM notification_outbox_lineage WHERE candidate_delivery_id = ?)")
}

fn lineage_proof_params(id: uuid::Uuid) -> Vec<crate::db::Value> {
    crate::db_params![id.to_string(), id.to_string()]
}

fn lineage_proof_allows(proof: Option<Row>) -> Result<bool, IngressUowError> {
    let proof = proof.ok_or(IngressUowError::EffectIntentConflict)?;
    Ok(!(proof.get::<bool>(0)? || !proof.get::<bool>(1)?))
}

fn pending_descendant_sql() -> String {
    {
        "EXISTS(SELECT 1 FROM ingress_effect_descendants WHERE descendant_key = ? AND settled_at IS NULL)".to_owned()
    }
}

/// UNIQUE-constraint collision. `notification_candidates`
/// carries stanza-identity constraints and a missed-call SID
/// constraint, all suppressed by untargeted `ON CONFLICT DO NOTHING`:
///
/// 1. The PRIMARY KEY on `(recipient_bare_jid,
///    conversation_jid, thread_id, stanza_id_by,
///    stanza_id, class)` — exact-identity dedup.
/// 2. The `idx_notification_candidates_identity` UNIQUE
///    index on `(recipient_bare_jid, conversation_jid,
///    thread_id, stanza_id, class)` — cross-archive
///    dedup for the same logical stanza minted under
///    different `by=` JIDs (XEP-0359).
///
/// 3. The missed-call index on `(recipient_bare_jid,
///    conversation_jid, call_sid)` — repeated retracts may
///    have distinct stanza identities but share one alert.
///
/// All are intended Duplicate triggers. Canonical callers resolve
/// the stored SID identity before attaching scheduling custody.
/// Any future constraint with different dedup semantics needs explicit
/// `ON CONFLICT (cols) DO NOTHING` for each path
/// (Greptile review on PR #758).
const INSERT_CANDIDATE_SQL: &str = r#"
                INSERT INTO notification_candidates (
                    recipient_bare_jid,
                    conversation_jid,
                    sender_jid,
                    thread_id,
                    stanza_id_by,
                    stanza_id,
                    class,
                    reason,
                    created_at_ms,
                    policy_error_count,
                    next_attempt_at_ms,
                    outboxed_at_ms,
                    suppressed_reason,
                    noping,
                    no_store,
                    no_permanent_store,
                    last_message_body,
                    reaction,
                    delivery_id,
                    call_sid,
                    call_video
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT DO NOTHING
                "#;

fn insert_candidate_params(
    candidate: &NotificationCandidate,
    created_at_ms: i64,
) -> Vec<crate::db::Value> {
    crate::db_params![
        candidate.recipient_bare_jid.to_string(),
        candidate.conversation_jid.to_string(),
        candidate.sender_jid.to_string(),
        candidate.thread_id.as_str(),
        candidate.archive_stanza_id.by.to_string(),
        candidate.archive_stanza_id.id.clone(),
        candidate.class.as_db_value(),
        candidate.reason.as_db_value(),
        created_at_ms,
        0_i64,
        i64::from(candidate.noping),
        i64::from(candidate.no_store),
        i64::from(candidate.no_permanent_store),
        candidate.last_message_body.clone(),
        i64::from(candidate.reaction),
        uuid::Uuid::new_v4().to_string(),
        candidate.call_session_id().map(|sid| sid.0.clone()),
        candidate.call_video().map(i64::from),
    ]
}

/// An insert that collided with a stored candidate coalesced into it.
fn record_coalesced(candidate: &NotificationCandidate) -> NotificationCandidateInsertOutcome {
    waddle_xmpp::telemetry::reliability::increment_push_candidate_coalesced();
    tracing::info!(
        notification_class = candidate.class().as_db_value(),
        push_stage = "coalesced",
        "push pipeline transition"
    );
    NotificationCandidateInsertOutcome::Duplicate
}

fn record_created(candidate: &NotificationCandidate) -> NotificationCandidateInsertOutcome {
    waddle_xmpp::telemetry::reliability::increment_push_candidate_created();
    tracing::info!(
        notification_class = candidate.class().as_db_value(),
        push_stage = "candidate_created",
        "push pipeline transition"
    );
    NotificationCandidateInsertOutcome::Inserted
}

const CANDIDATE_FOR_LINEAGE_SQL: &str = "SELECT recipient_bare_jid,conversation_jid,sender_jid,thread_id,stanza_id_by,stanza_id,class,reason,policy_error_count,noping,no_store,no_permanent_store,last_message_body,reaction,delivery_id,call_sid,call_video,quarantined_at_ms FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND class = ? AND call_sid = ?";

/// The session a missed-call candidate resolves its scheduling custody by;
/// `None` for any other class, which is its own scheduling candidate.
fn missed_call_session(
    candidate: &NotificationCandidate,
) -> Result<Option<&SessionId>, IngressUowError> {
    if candidate.class != NotificationClass::MissedCall {
        return Ok(None);
    }
    candidate
        .call_session_id()
        .map(Some)
        .ok_or(IngressUowError::EffectIntentConflict)
}

fn candidate_for_lineage_params(
    candidate: &NotificationCandidate,
    session_id: &SessionId,
) -> Vec<crate::db::Value> {
    crate::db_params![
        candidate.recipient_bare_jid.to_string(),
        candidate.conversation_jid.to_string(),
        candidate.class.as_db_value(),
        session_id.0.clone(),
    ]
}

fn decode_lineage_candidate(row: Option<Row>) -> Result<NotificationCandidate, IngressUowError> {
    let row = row.ok_or(IngressUowError::EffectIntentConflict)?;
    if row.get::<Option<i64>>(17)?.is_some() {
        return Err(IngressUowError::EffectIntentConflict);
    }
    decode_candidate(&row).map_err(|_| IngressUowError::EffectIntentConflict)
}

const ADOPT_DELIVERY_ID_SQL: &str = "UPDATE notification_candidates SET delivery_id = ? WHERE recipient_bare_jid = ? AND conversation_jid = ? AND thread_id = ? AND stanza_id = ? AND class = ? AND delivery_id IS NULL AND quarantined_at_ms IS NULL";

const READ_DELIVERY_ID_SQL: &str = "SELECT delivery_id FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND thread_id = ? AND stanza_id = ? AND class = ? AND quarantined_at_ms IS NULL";

const LOCK_CANDIDATE_SQL: &str = "SELECT quarantined_at_ms FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND thread_id = ? AND stanza_id = ? AND class = ?";

/// The stanza identity every candidate lookup by logical identity binds.
fn candidate_identity_params(candidate: &NotificationCandidate) -> Vec<crate::db::Value> {
    crate::db_params![
        candidate.recipient_bare_jid.to_string(),
        candidate.conversation_jid.to_string(),
        candidate.thread_id.as_str(),
        candidate.archive_stanza_id.id.clone(),
        candidate.class.as_db_value(),
    ]
}

fn adopt_delivery_id_params(candidate: &NotificationCandidate) -> Vec<crate::db::Value> {
    let mut params = crate::db_params![uuid::Uuid::new_v4().to_string()];
    params.extend(candidate_identity_params(candidate));
    params
}

fn decode_delivery_id(row: Option<Row>) -> Result<Option<uuid::Uuid>, DatabaseError> {
    let Some(row) = row else {
        return Ok(None);
    };
    row.get::<Option<String>>(0)?
        .map(|raw| {
            uuid::Uuid::parse_str(&raw).map_err(|_| {
                DatabaseError::QueryFailed("invalid notification delivery identity".to_string())
            })
        })
        .transpose()
}

/// A candidate row that exists and was not quarantined.
fn unquarantined(row: Option<Row>) -> Result<bool, IngressUowError> {
    Ok(match row {
        Some(row) => row.get::<Option<i64>>(0)?.is_none(),
        None => false,
    })
}

const LINEAGE_JOBS_SQL: &str = "SELECT job_id FROM notification_outbox_lineage WHERE candidate_delivery_id = ? AND settled_at_ms IS NULL ORDER BY job_id";

/// What a candidate's scheduling row says about its custody.
struct LineageState {
    outboxed: bool,
    pending_bridge: bool,
    established_history: bool,
}

impl LineageState {
    /// Existing unresolved bridges are durable unknown fanout, including
    /// legacy history. Copying known children cannot discharge that proof.
    fn settles_history(&self) -> bool {
        !self.pending_bridge && self.established_history
    }
}

fn lineage_state_sql() -> String {
    let pending = pending_descendant_sql();
    format!("SELECT outboxed_at_ms, {pending}, suppressed_reason, EXISTS(SELECT 1 FROM notification_outbox_lineage WHERE candidate_delivery_id = ?) FROM notification_candidates WHERE delivery_id = ?")
}

fn lineage_state_params(id: uuid::Uuid) -> Vec<crate::db::Value> {
    crate::db_params![id.to_string(), id.to_string(), id.to_string()]
}

fn lineage_state(row: Option<Row>) -> Result<LineageState, IngressUowError> {
    let row = row.ok_or(IngressUowError::EffectIntentConflict)?;
    let suppression = row.get::<Option<String>>(2)?;
    if let Some(reason) = &suppression {
        SuppressedReason::from_db_value(reason)
            .map_err(|_| IngressUowError::EffectIntentConflict)?;
    }
    Ok(LineageState {
        outboxed: row.get::<Option<i64>>(0)?.is_some(),
        pending_bridge: row.get::<bool>(1)?,
        established_history: suppression.is_some() || row.get::<bool>(3)?,
    })
}

fn lineage_job(row: &Row) -> Result<uuid::Uuid, IngressUowError> {
    let job: String = row.get(0)?;
    uuid::Uuid::parse_str(&job).map_err(|_| IngressUowError::EffectIntentConflict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification_outbox::test_support::{bare, store};
    use crate::notification_outbox::{NotificationCall, NotificationMessageHints, StanzaId};

    #[test]
    fn call_push_history_limits_include_burst_boundary_and_future_rows() {
        let receipt_ms = 4_000_000;
        for (age_ms, expected) in [(59_999, true), (60_000, true), (60_001, false), (-1, true)] {
            assert_eq!(
                call_push_history_rate_limited(&[receipt_ms - age_ms; 3], receipt_ms),
                expected,
                "age {age_ms}",
            );
        }
        assert!(!call_push_history_rate_limited(
            &[receipt_ms; 2],
            receipt_ms
        ));
        assert!(!call_push_history_rate_limited(
            &[receipt_ms - 60_001; 9],
            receipt_ms
        ));
        assert!(call_push_history_rate_limited(
            &[receipt_ms - 3_600_000; 10],
            receipt_ms
        ));
    }

    #[tokio::test]
    async fn call_push_rate_limit_uses_inclusive_receipt_windows() {
        let recipient = bare("alice@example.com");
        let caller = bare("bob@example.com");
        let own = StanzaId::new("new-call", recipient.clone().into());
        let receipt_ms = 4_000_000;
        let receipt = DateTime::from_timestamp_millis(receipt_ms).expect("receipt");
        for (count, age_ms, expected) in [
            (2, 0, false),
            (3, 59_999, true),
            (3, 60_000, true),
            (3, 60_001, false),
            (9, 3_599_999, false),
            (10, 3_599_999, true),
            (10, 3_600_000, true),
            (10, 3_600_001, false),
            (3, -1, true),
        ] {
            let store = store().await;
            let mut tx = store.db.begin().await.expect("transaction");
            for index in 0..count {
                let candidate = NotificationCandidate::call_with_hints(
                    recipient.clone(),
                    "bob@example.com/phone".parse().expect("sender"),
                    StanzaId::new(format!("call-{index}"), recipient.clone().into()),
                    NotificationCall {
                        session_id: SessionId(format!("session-{index}")),
                        video: false,
                    },
                    NotificationMessageHints::none(),
                )
                .expect("call");
                NotificationOutboxStore::insert_candidate_in_transaction(
                    &mut tx,
                    &candidate,
                    receipt_ms - age_ms,
                )
                .await
                .expect("insert");
            }
            tx.commit().await.expect("commit");
            assert_eq!(
                store
                    .call_push_rate_limited(&recipient, &caller, &own, receipt)
                    .await
                    .expect("limit"),
                expected,
                "{count} rows aged {age_ms} ms",
            );
        }
    }

    #[tokio::test]
    async fn call_push_rate_limit_excludes_own_identity_and_other_scopes_but_counts_all_states() {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let caller = bare("bob@example.com");
        let receipt_ms = 4_000_000;
        let receipt = DateTime::from_timestamp_millis(receipt_ms).expect("receipt");
        for (recipient, sender, stanza, missed) in [
            (recipient.clone(), "bob@example.com/phone", "own", false),
            (
                bare("other@example.com"),
                "bob@example.com/phone",
                "other-recipient",
                false,
            ),
            (
                recipient.clone(),
                "other@example.com/phone",
                "other-caller",
                false,
            ),
            (recipient.clone(), "bob@example.com/phone", "missed", true),
            (
                recipient.clone(),
                "bob@example.com/phone",
                "suppressed",
                false,
            ),
            (
                recipient.clone(),
                "bob@example.com/phone",
                "quarantined",
                false,
            ),
        ] {
            let session_id = SessionId(stanza.into());
            let identity = StanzaId::new(stanza, recipient.clone().into());
            let hints = NotificationMessageHints::none();
            let candidate = if missed {
                NotificationCandidate::missed_call_with_hints(
                    recipient,
                    sender.parse().expect("sender"),
                    identity,
                    session_id,
                    hints,
                )
            } else {
                NotificationCandidate::call_with_hints(
                    recipient,
                    sender.parse().expect("sender"),
                    identity,
                    NotificationCall {
                        session_id,
                        video: false,
                    },
                    hints,
                )
            }
            .expect("candidate");
            let mut tx = store.db.begin().await.expect("transaction");
            NotificationOutboxStore::insert_candidate_in_transaction(
                &mut tx, &candidate, receipt_ms,
            )
            .await
            .expect("insert");
            tx.execute(
                "UPDATE notification_candidates SET outboxed_at_ms = ?, suppressed_reason = ?, quarantined_at_ms = ? WHERE stanza_id = ?",
                crate::db_params![
                    (stanza == "suppressed").then_some(receipt_ms),
                    (stanza == "suppressed").then_some("waddle_dnd"),
                    (stanza == "quarantined").then_some(receipt_ms),
                    stanza,
                ],
            ).await.expect("candidate state");
            tx.commit().await.expect("commit");
        }
        // Only the suppressed and quarantined rows count, even when the retry's
        // archive authority differs: the query excludes the stanza id alone.
        let retry = StanzaId::new("own", caller.clone().into());
        assert!(!store
            .call_push_rate_limited(&recipient, &caller, &retry, receipt)
            .await
            .expect("retry"));
        // Without that self exclusion, own + suppressed + quarantined reach three.
        let new = StanzaId::new("new", recipient.clone().into());
        assert!(store
            .call_push_rate_limited(&recipient, &caller, &new, receipt)
            .await
            .expect("new call"));
    }

    #[tokio::test]
    async fn recent_call_evidence_uses_receipt_window_and_original_scope() {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let caller = bare("bob@example.com");
        // Long before the current wall clock: recovery must use this frozen receipt.
        let receipt = DateTime::from_timestamp_millis(1_000_000).expect("receipt");
        for (sid, created_at, outboxed, suppressed, quarantined, expected) in [
            ("lower-bound", 940_000, false, false, false, true),
            ("upper-bound", 1_000_000, false, false, false, true),
            ("expired", 939_999, false, false, false, false),
            // The database clock may run ahead of this process.
            ("clock-ahead", 1_000_001, false, false, false, true),
            ("outboxed", 980_000, true, false, false, true),
            ("suppressed", 980_000, true, true, false, true),
            ("quarantined", 980_000, false, false, true, false),
        ] {
            let session_id = SessionId(sid.to_owned());
            let candidate = NotificationCandidate::call_with_hints(
                recipient.clone(),
                "bob@example.com/phone".parse().expect("sender"),
                StanzaId::new(sid, recipient.clone().into()),
                NotificationCall {
                    session_id: session_id.clone(),
                    video: true,
                },
                NotificationMessageHints::none(),
            )
            .expect("call");
            let mut tx = store.db.begin().await.expect("insert transaction");
            NotificationOutboxStore::insert_candidate_in_transaction(
                &mut tx, &candidate, created_at,
            )
            .await
            .expect("insert evidence");
            tx.execute(
                "UPDATE notification_candidates SET outboxed_at_ms = ?, suppressed_reason = ?, quarantined_at_ms = ? WHERE stanza_id = ?",
                crate::db_params![
                    outboxed.then_some(created_at),
                    suppressed.then_some("waddle_dnd"),
                    quarantined.then_some(created_at),
                    sid,
                ],
            )
            .await
            .expect("evidence state");
            tx.commit().await.expect("evidence commit");
            assert_eq!(
                store
                    .has_recent_call_candidate(&recipient, &caller, &session_id, receipt)
                    .await
                    .expect("evidence lookup"),
                expected,
                "{sid}",
            );
        }
        for (recipient, caller, sid) in [
            (bare("other@example.com"), caller.clone(), "upper-bound"),
            (recipient.clone(), bare("other@example.com"), "upper-bound"),
            (recipient.clone(), caller.clone(), "unknown"),
        ] {
            assert!(!store
                .has_recent_call_candidate(&recipient, &caller, &SessionId(sid.into()), receipt)
                .await
                .expect("scope lookup"));
        }
    }

    #[tokio::test]
    async fn missed_call_sid_resolution_preserves_first_candidate_and_rejects_quarantine() {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let candidate = |stanza: &str| {
            NotificationCandidate::missed_call_with_hints(
                recipient.clone(),
                "bob@example.com/phone".parse().expect("sender"),
                StanzaId::new(stanza, recipient.clone().into()),
                SessionId("shared-call".into()),
                NotificationMessageHints::none(),
            )
            .expect("missed call")
        };
        let first = candidate("first-retract");
        let duplicate = candidate("second-retract");
        let mut tx = store.db.begin().await.expect("transaction");
        assert_eq!(
            NotificationOutboxStore::insert_candidate_in_transaction(&mut tx, &first, 1)
                .await
                .expect("first"),
            NotificationCandidateInsertOutcome::Inserted
        );
        assert_eq!(
            NotificationOutboxStore::insert_candidate_in_transaction(&mut tx, &duplicate, 2)
                .await
                .expect("duplicate"),
            NotificationCandidateInsertOutcome::Duplicate
        );
        let stored =
            NotificationOutboxStore::candidate_for_lineage_in_transaction(&mut tx, &duplicate)
                .await
                .expect("resolve duplicate custody");
        assert_eq!(stored.archive_stanza_id(), first.archive_stanza_id());
        assert!(stored.call().is_none());
        assert_eq!(stored.call_session_id(), duplicate.call_session_id());
        assert!(stored.delivery_id.is_some());
        tx.execute(
            "UPDATE notification_candidates SET quarantined_at_ms = 3",
            (),
        )
        .await
        .expect("quarantine");
        assert!(matches!(
            NotificationOutboxStore::candidate_for_lineage_in_transaction(&mut tx, &duplicate)
                .await,
            Err(IngressUowError::EffectIntentConflict)
        ));
        tx.commit().await.expect("commit");
    }
}
