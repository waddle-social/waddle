//! Observation work as synchronous writer closures: claim, start, validate
//! and finish each run as one command on the tenant's writer thread, so no
//! observation transaction is held across an await. Each issues the
//! statements of its awaited counterpart in the same order, and refuses the
//! same way.

use uuid::Uuid;
use waddle_extensions::{RoomMessageSource, RoomObservationOutcome, RoomObservationSubscription};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::ownership::NodeIdentity;

use crate::db::{Row, WriteTransaction};
use crate::ingress_uow::{
    DeliveryEffectRepository, EffectDeliveryBinding, EffectDescendantRepository,
};

use super::sources_write::{
    active_subscription_in_write, load_source_in_write, lock_canonical_keys_in_write,
    terminal_receipt_in_write,
};
use super::work::{
    decode_work, eligible_for_claim, failure_category, retry_delay_ms, skip_category, CurrentRow,
    CurrentWork, LEASE_MS, MAX_ATTEMPTS, QUARANTINE_CATEGORY,
};
use super::{ObservationError, ObservationWork};

const CLAIM_CANDIDATES_SQL: &str = "SELECT id, source_key, message_key FROM extension_room_observation_work WHERE plugin_id = ? AND generation = ? AND identity = ? AND room_jid = ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status IN ('leased', 'started') AND lease_until_ms <= ?)) ORDER BY due_at_ms, id LIMIT 32";

const CLAIM_WORK_SQL: &str = "SELECT id, message_key, source_json, body, attempt, revision, status, due_at_ms, lease_until_ms, terminal_category FROM extension_room_observation_work WHERE id = ?";

const SETTLE_WORK_SQL: &str = "UPDATE extension_room_observation_work SET status = ?, terminal_category = ?, body = '', lease_id = NULL, lease_until_ms = NULL, settled_at_ms = ? WHERE id = ? AND status IN ('pending', 'leased', 'started')";

const LEASE_SQL: &str = "UPDATE extension_room_observation_work SET status = 'leased', lease_id = ?, lease_until_ms = ?, lease_node_id = ?, lease_node_incarnation = ?, attempt = CASE WHEN attempt < 4294967295 THEN attempt + 1 ELSE attempt END WHERE id = ? AND ((status = 'pending' AND due_at_ms <= ?) OR (status = 'leased' AND lease_until_ms <= ?))";

const LEASED_WORK_SQL: &str =
    "SELECT id, message_key, source_json, body, attempt FROM extension_room_observation_work WHERE id = ?";

const WORK_SOURCE_SQL: &str = "SELECT source_key FROM extension_room_observation_work WHERE id = ?";

const CURRENT_WORK_SQL: &str = "SELECT lease_id, status, source_json, attempt, message_key, generation, identity, room_jid, plugin_id, lease_until_ms, lease_node_id, lease_node_incarnation, terminal_category FROM extension_room_observation_work WHERE id = ?";

const START_SQL: &str = "UPDATE extension_room_observation_work SET status = 'started' WHERE id = ? AND lease_id = ? AND status = 'leased' AND lease_until_ms > ?";

const INSERT_PUBLICATION_SQL: &str = "INSERT INTO extension_room_publications (id, work_id, output_index, source_key, plugin_id, generation, identity, room_jid, revision, source_json, payload_json, status) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending') ON CONFLICT (work_id, output_index) DO NOTHING";

const PUBLICATION_ID_SQL: &str =
    "SELECT id FROM extension_room_publications WHERE work_id = ? AND output_index = ?";

const FINISH_SQL: &str = "UPDATE extension_room_observation_work SET status = ?, terminal_category = ?, due_at_ms = ?, body = CASE WHEN ? = 'pending' THEN body ELSE '' END, lease_id = NULL, lease_until_ms = NULL, usage_json = ?, settled_at_ms = ? WHERE id = ? AND lease_id = ? AND status = 'started'";

fn parse_key(value: &str) -> Result<MessageKey, ObservationError> {
    Ok(MessageKey::from_storage(
        Uuid::parse_str(value).map_err(|_| ObservationError::Codec)?,
    ))
}

/// One unlocked candidate of a claim: its work id and the two canonical keys
/// the claim locks before it touches the work row.
struct Candidate {
    id: String,
    source_key: MessageKey,
    message_key: MessageKey,
}

fn claim_candidates(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    generation: i64,
    now_ms: i64,
) -> Result<Vec<Candidate>, ObservationError> {
    let mut rows = tx.query(
        CLAIM_CANDIDATES_SQL,
        crate::db_params![
            subscription.plugin.as_str(),
            generation,
            subscription.identity.as_str(),
            subscription.room.to_string(),
            now_ms,
            now_ms
        ],
    )?;
    let mut raw = Vec::new();
    while let Some(row) = rows.next_row() {
        let id: String = row.get(0)?;
        let source_key: String = row.get(1)?;
        let message_key: String = row.get(2)?;
        raw.push((id, source_key, message_key));
    }
    raw.into_iter()
        .map(|(id, source_key, message_key)| {
            Ok(Candidate {
                id,
                source_key: parse_key(&source_key)?,
                message_key: parse_key(&message_key)?,
            })
        })
        .collect()
}

/// A candidate's work row, as read under the source and canonical locks.
struct ClaimRow {
    revision: i64,
    message_key: String,
    source_json: String,
    attempt: i64,
    status: String,
    due_at_ms: i64,
    lease_until_ms: Option<i64>,
    category: Option<String>,
}

fn decode_claim_row(row: &Row) -> Result<ClaimRow, ObservationError> {
    Ok(ClaimRow {
        revision: row.get(5)?,
        message_key: row.get(1)?,
        source_json: row.get(2)?,
        attempt: row.get(4)?,
        status: row.get(6)?,
        due_at_ms: row.get(7)?,
        lease_until_ms: row.get(8)?,
        category: row.get(9)?,
    })
}

/// Close a candidate's work row and record the receipt of its terminal
/// category.
fn settle_work(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    work_id: &str,
    message_key: &str,
    (status, category): (&'static str, &'static str),
    now_ms: i64,
) -> Result<(), ObservationError> {
    tx.execute(
        SETTLE_WORK_SQL,
        crate::db_params![status, category, now_ms, work_id],
    )?;
    terminal_receipt_in_write(tx, subscription, parse_key(message_key)?, category, now_ms)
}

/// Whether the work row still carries the current revision of its live source.
fn is_current_source(
    source: Option<&super::sources::StoredSource>,
    revision: i64,
    snapshot: &RoomMessageSource,
) -> bool {
    source.is_some_and(|source| {
        !source.retracted
            && u64::try_from(revision).ok() == Some(source.source.revision.get())
            && *snapshot == source.source
    })
}

/// Lease one candidate, or settle it when it cannot be claimed. `None` moves
/// on to the next candidate.
fn claim_candidate(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    owner: &NodeIdentity,
    candidate: &Candidate,
    now_ms: i64,
) -> Result<Option<ObservationWork>, ObservationError> {
    let source = load_source_in_write(tx, candidate.source_key)?;
    let id = &candidate.id;
    let Some(work) = tx
        .query_one(CLAIM_WORK_SQL, crate::db_params![id])?
        .as_ref()
        .map(decode_claim_row)
        .transpose()?
    else {
        return Ok(None);
    };
    // Candidate selection is deliberately unlocked so the source can be
    // locked first. Recheck the due predicate after both locks: another
    // worker may have just leased its final attempt.
    if !eligible_for_claim(&work.status, work.due_at_ms, work.lease_until_ms, now_ms) {
        return Ok(None);
    }
    let snapshot: RoomMessageSource = serde_json::from_str(&work.source_json)?;
    if !is_current_source(source.as_ref(), work.revision, &snapshot) {
        let outcome = ("stale", "source_changed");
        settle_work(tx, subscription, id, &work.message_key, outcome, now_ms)?;
        return Ok(None);
    }
    if work.status == "started" || work.category.as_deref() == Some(QUARANTINE_CATEGORY) {
        let outcome = ("terminal", QUARANTINE_CATEGORY);
        settle_work(tx, subscription, id, &work.message_key, outcome, now_ms)?;
        return Ok(None);
    }
    if u32::try_from(work.attempt)
        .ok()
        .is_none_or(|attempt| attempt >= MAX_ATTEMPTS)
    {
        let outcome = ("terminal", "retry_exhausted");
        settle_work(tx, subscription, id, &work.message_key, outcome, now_ms)?;
        return Ok(None);
    }
    lease(tx, subscription, owner, id, now_ms)
}

fn lease(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    owner: &NodeIdentity,
    id: &str,
    now_ms: i64,
) -> Result<Option<ObservationWork>, ObservationError> {
    let lease = Uuid::now_v7();
    let changed = tx.execute(
        LEASE_SQL,
        crate::db_params![
            lease.to_string(),
            now_ms.saturating_add(LEASE_MS),
            owner.node_id.clone(),
            owner.node_epoch.clone(),
            id,
            now_ms,
            now_ms
        ],
    )?;
    if changed != 1 {
        return Ok(None);
    }
    let row = tx
        .query_one(LEASED_WORK_SQL, crate::db_params![id])?
        .ok_or(ObservationError::Database)?;
    decode_work(&row, subscription, lease, owner.clone()).map(Some)
}

/// Lease the next due work of `subscription`: its candidates are listed
/// without a lock, then their canonical rows and observer configuration are
/// locked before any work row.
pub(super) fn claim_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    now_ms: i64,
) -> Result<Option<ObservationWork>, ObservationError> {
    let owner = NodeIdentity::local();
    let generation = i64::try_from(subscription.generation.get())
        .map_err(|_| ObservationError::GenerationOutOfRange)?;
    // Query candidates without a row lock, then lock the source before the
    // work row. The per-room actor applies the configured concurrency cap;
    // distinct source jobs may have independent active leases.
    let candidates = claim_candidates(tx, subscription, generation, now_ms)?;
    let canonical_keys: Vec<MessageKey> = candidates
        .iter()
        .flat_map(|candidate| [candidate.source_key, candidate.message_key])
        .collect();
    lock_canonical_keys_in_write(tx, &canonical_keys)?;
    if !active_subscription_in_write(tx, subscription)? {
        return Ok(None);
    }
    for candidate in &candidates {
        if let Some(work) = claim_candidate(tx, subscription, &owner, candidate, now_ms)? {
            return Ok(Some(work));
        }
    }
    Ok(None)
}

/// The work row of `work` when its lease, source and subscription are still
/// current, under the canonical, configuration and source locks.
fn current_work_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    work: &ObservationWork,
    expected_status: &str,
    start_at_ms: Option<i64>,
) -> Result<Option<CurrentWork>, ObservationError> {
    if NodeIdentity::local() != work.owner {
        return Ok(None);
    }
    let Some(row) = tx.query_one(WORK_SOURCE_SQL, crate::db_params![work.id.to_string()])? else {
        return Ok(None);
    };
    let source_key: String = row.get(0)?;
    let key = parse_key(&source_key)?;
    lock_canonical_keys_in_write(tx, &[work.message_key, key])?;
    if !active_subscription_in_write(tx, &work.subscription)? {
        return Ok(None);
    }
    let Some(source) = load_source_in_write(tx, key)? else {
        return Ok(None);
    };
    if source.retracted || source.source != work.source {
        return Ok(None);
    }
    let Some(row) = tx.query_one(CURRENT_WORK_SQL, crate::db_params![work.id.to_string()])? else {
        return Ok(None);
    };
    CurrentRow::decode(&row, source_key)?.accept(work, expected_status, start_at_ms)
}

/// Whether the started work is current and bound to its delivery.
pub(super) fn validate_started_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    work: &ObservationWork,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    if current_work_in_write(tx, work, "started", Some(now_ms))?.is_none() {
        return Ok(false);
    }
    let key =
        DeliveryEffectRepository::bind_effect_in_write(tx, work.message_key, &work.effect_key())
            .map_err(ObservationError::from)?;
    Ok(key == EffectDeliveryBinding::Bound(work.delivery_key()))
}

/// Mark leased work started and bind its delivery.
pub(super) fn start_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    work: &ObservationWork,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    if current_work_in_write(tx, work, "leased", Some(now_ms))?.is_none() {
        return Ok(false);
    }
    DeliveryEffectRepository::bind_effect_in_write(tx, work.message_key, &work.effect_key())
        .map_err(ObservationError::from)?;
    Ok(tx.execute(
        START_SQL,
        crate::db_params![work.id.to_string(), work.lease.to_string(), now_ms],
    )? == 1)
}

/// What a finished observation does to its work row: its status, terminal
/// category, next due time and usage.
struct Disposition {
    status: &'static str,
    category: &'static str,
    due_at_ms: i64,
    usage: Option<String>,
}

impl Disposition {
    fn settled(category: &'static str, now_ms: i64) -> Self {
        Self {
            status: "terminal",
            category,
            due_at_ms: now_ms,
            usage: None,
        }
    }

    /// `None` leaves the work row as it is.
    fn of_unpublished(
        outcome: &RoomObservationOutcome,
        current: &CurrentWork,
        now_ms: i64,
    ) -> Result<Option<Self>, ObservationError> {
        Ok(Some(match outcome {
            // Any row already marked quarantined settles immediately without re-dispatch.
            RoomObservationOutcome::NotInvoked
            | RoomObservationOutcome::PermanentFailure(_)
            | RoomObservationOutcome::NotApplicable(_)
                if current.quarantined =>
            {
                Self::settled(QUARANTINE_CATEGORY, now_ms)
            }
            RoomObservationOutcome::NotInvoked
                if u32::try_from(current.attempt)
                    .ok()
                    .is_some_and(|n| n < MAX_ATTEMPTS) =>
            {
                Self {
                    status: "pending",
                    category: "not_invoked",
                    due_at_ms: now_ms.saturating_add(retry_delay_ms(
                        u32::try_from(current.attempt).map_err(|_| ObservationError::Codec)?,
                    )),
                    usage: None,
                }
            }
            RoomObservationOutcome::NotInvoked => Self::settled("retry_exhausted", now_ms),
            // An error after runtime entry leaves provider/guest side effects unknown.
            // Quarantine immediately as terminal `unknown_after_send` and never re-dispatch.
            RoomObservationOutcome::UnresolvedFailure(_) => {
                Self::settled(QUARANTINE_CATEGORY, now_ms)
            }
            RoomObservationOutcome::PermanentFailure(failure) => {
                Self::settled(failure_category(*failure), now_ms)
            }
            RoomObservationOutcome::NotApplicable(skip) => {
                Self::settled(skip_category(*skip), now_ms)
            }
            _ => return Ok(None),
        }))
    }
}

/// Persist each approved payload as a pending publication and attach it to
/// the canonical effect. An already persisted output keeps its original
/// approved payload and publication identity, including during upgraded
/// recovery.
fn persist_publications(
    tx: &mut WriteTransaction<'_, '_>,
    work: &ObservationWork,
    current: &CurrentWork,
    result: &waddle_extensions::RoomObservationResult,
) -> Result<(), ObservationError> {
    for (index, payload) in result.payloads.iter().enumerate() {
        let output_index = i64::try_from(index).map_err(|_| ObservationError::Codec)?;
        tx.execute(
            INSERT_PUBLICATION_SQL,
            crate::db_params![
                Uuid::now_v7().to_string(),
                work.id.to_string(),
                output_index,
                &current.source_key,
                work.subscription.plugin.as_str(),
                current.generation,
                work.subscription.identity.as_str(),
                work.subscription.room.to_string(),
                i64::try_from(work.source.revision.get()).map_err(|_| ObservationError::Codec)?,
                &current.source_json,
                serde_json::to_string(payload)?
            ],
        )?;
        let id: String = tx
            .query_one(
                PUBLICATION_ID_SQL,
                crate::db_params![work.id.to_string(), output_index],
            )?
            .ok_or(ObservationError::Database)?
            .get(0)?;
        let publication_id = Uuid::parse_str(&id).map_err(|_| ObservationError::Codec)?;
        EffectDescendantRepository::attach_raw_in_write(
            tx,
            work.message_key,
            &work.effect_key(),
            publication_id,
        )
        .map_err(ObservationError::from)?;
    }
    Ok(())
}

/// Settle started work with the observer's outcome.
pub(super) fn finish_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    work: &ObservationWork,
    outcome: &RoomObservationOutcome,
    now_ms: i64,
) -> Result<bool, ObservationError> {
    let Some(current) = current_work_in_write(tx, work, "started", Some(now_ms))? else {
        return Ok(false);
    };
    let disposition = match outcome {
        RoomObservationOutcome::Completed(result) => {
            persist_publications(tx, work, &current, result)?;
            Disposition {
                status: "completed",
                category: "completed",
                due_at_ms: now_ms,
                usage: result
                    .usage
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
            }
        }
        _ => match Disposition::of_unpublished(outcome, &current, now_ms)? {
            Some(disposition) => disposition,
            None => return Ok(false),
        },
    };
    // Retention measures settled history from this commit; a retry stays
    // active and therefore carries no settlement time.
    let settled_at_ms = (disposition.status != "pending").then_some(now_ms);
    tx.execute(
        FINISH_SQL,
        crate::db_params![
            disposition.status,
            disposition.category,
            disposition.due_at_ms,
            disposition.status,
            disposition.usage,
            settled_at_ms,
            work.id.to_string(),
            work.lease.to_string()
        ],
    )?;
    if disposition.status != "pending" {
        terminal_receipt_in_write(
            tx,
            &work.subscription,
            work.message_key,
            disposition.category,
            now_ms,
        )?;
    }
    Ok(true)
}
