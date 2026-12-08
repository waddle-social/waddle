//! Durable exclusion at the resource queue boundary. A started attempt is
//! retried only after a bounded ambiguity window; lost acknowledgements can
//! then duplicate delivery, but cannot suppress offline delivery forever.
use std::time::Duration;

use jid::FullJid;
use uuid::Uuid;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::ownership::NodeIdentity;

use super::{CanonicalMessageRepository, IngressUowError, IngressUowTransaction};
use crate::db::{Row, WriteTransaction};
use crate::ingress::decision::EffectReceiptKey;

/// One resource within a recorded effect. The caller must authorize the resource
/// against the frozen intent before claiming; the foreign key validates only the
/// message and receipt identity, not the audience or effect kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendObligation {
    pub message: MessageKey,
    pub receipt: EffectReceiptKey,
    pub recipient: FullJid,
}

/// Capability returned only after winning the durable claim. Commit its
/// transaction before using it to start a queue attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendLease {
    obligation: SendObligation,
    owner: NodeIdentity,
    token: Uuid,
    recovered: bool,
    previously_started: bool,
}

/// Whether this obligation can begin a new queue attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendClaim {
    /// Commit the claim transaction before starting this reservation.
    Acquired(SendLease),
    /// Another unexpired reservation owns this obligation.
    Busy,
    /// An attempt started, but its outcome is unknown; this is not delivery proof.
    Ambiguous,
    /// A previous holder durably recorded enqueue success.
    Completed,
}

/// Durable state observed without minting a claim capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendAttemptStatus {
    Leased,
    Started,
    ExpiredStarted,
    ExpiredLease,
    Completed,
}

/// Bound uncertainty independently of the short pre-invocation reservation.
const STARTED_GRACE_MS: i64 = 60_000;

pub(crate) use waddle_db::ingress_retry::database_clock;

/// Transaction-scoped queue exclusion, independent of delivery authorization.
///
/// Like the other ingress repositories, mutations take a caller-owned unit of
/// work transaction. The caller must commit a successful `start` before touching
/// the sink and retain its socket-owner witness across database awaits.
/// The supplied node identity records the lease holder; it is not a live node
/// authority guard. Callers must separately fence node rotation or shutdown at
/// the actual sink boundary.
pub struct SendAttemptRepository;

impl SendAttemptRepository {
    /// Serialize claims on the canonical message, including the absent-row
    /// case. Expired starts may also be reclaimed: availability wins over
    /// suppressing every duplicate after an unknown outcome.
    pub async fn claim(
        tx: &mut IngressUowTransaction<'_>,
        obligation: &SendObligation,
        owner: &NodeIdentity,
        duration: Duration,
    ) -> Result<SendClaim, IngressUowError> {
        let ttl = claim_ttl(owner, duration)?;
        let status = Self::status(tx, obligation).await?;
        let (recovered, previously_started) = match claim_plan(status) {
            ClaimPlan::Take {
                recovered,
                previously_started,
            } => (recovered, previously_started),
            ClaimPlan::Return(claim) => return Ok(claim),
        };
        let lease = new_lease(obligation, owner, recovered, previously_started);
        let params = claim_params(&lease, ttl);
        tx.transaction_mut().execute(&claim_sql(), params).await?;
        Ok(SendClaim::Acquired(lease))
    }

    /// [`Self::claim`] inside a synchronous write closure: the same
    /// statements in the same order.
    pub(crate) fn claim_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
        owner: &NodeIdentity,
        duration: Duration,
    ) -> Result<SendClaim, IngressUowError> {
        let ttl = claim_ttl(owner, duration)?;
        let status = Self::status_in_write(tx, obligation)?;
        let (recovered, previously_started) = match claim_plan(status) {
            ClaimPlan::Take {
                recovered,
                previously_started,
            } => (recovered, previously_started),
            ClaimPlan::Return(claim) => return Ok(claim),
        };
        let lease = new_lease(obligation, owner, recovered, previously_started);
        let params = claim_params(&lease, ttl);
        tx.execute(&claim_sql(), params)?;
        Ok(SendClaim::Acquired(lease))
    }

    /// Inspect exclusion without claiming. The canonical lock also interlocks
    /// this read with new detached custody allocations.
    pub(crate) async fn status(
        tx: &mut IngressUowTransaction<'_>,
        obligation: &SendObligation,
    ) -> Result<Option<SendAttemptStatus>, IngressUowError> {
        lock(tx, obligation).await?;
        let mut rows = tx
            .transaction_mut()
            .query(&status_sql(), status_params(obligation))
            .await?;
        decode_status(rows.next().await?)
    }

    /// [`Self::status`] inside a synchronous write closure.
    pub(crate) fn status_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
    ) -> Result<Option<SendAttemptStatus>, IngressUowError> {
        lock_in_write(tx, obligation)?;
        decode_status(tx.query_one(&status_sql(), status_params(obligation))?)
    }

    /// Earliest active delivery deadline, measured using the database clock.
    /// Maintenance can sleep until this bound without treating the row as
    /// permanently unsupported. Expired attempts remain immediately runnable.
    pub(crate) async fn next_retry_delay(
        tx: &mut IngressUowTransaction<'_>,
        message: MessageKey,
    ) -> Result<Option<Duration>, IngressUowError> {
        let (key, clock) = dialect(tx);
        let sql = format!(
            "SELECT MIN(expires_at_ms - {clock}) FROM ingress_send_attempts WHERE message_key = {key} AND state IN (0, 1)"
        );
        let mut rows = tx
            .transaction_mut()
            .query(&sql, crate::db_params![message.to_storage().to_string()])
            .await?;
        let delay: Option<i64> = rows
            .next()
            .await?
            .ok_or(IngressUowError::InvalidStoredSendAttempt)?
            .get(0)?;
        Ok(delay.map(|delay| Duration::from_millis(u64::try_from(delay).unwrap_or(0))))
    }

    /// An expired start or an expired never-started reservation, inside a
    /// synchronous write closure. Both have expired send authority: eligible
    /// for offline handoff subject to the custody and active-sibling checks,
    /// not proof that nothing was sent.
    pub(crate) fn has_expired_attempt_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
    ) -> Result<bool, IngressUowError> {
        Ok(matches!(
            Self::status_in_write(tx, obligation)?,
            Some(SendAttemptStatus::ExpiredStarted | SendAttemptStatus::ExpiredLease)
        ))
    }

    /// Revoke an expired reservation or started token only while committing its replacement
    /// custody/settlement. This is not evidence that the old socket never sent.
    #[cfg(test)]
    pub(crate) async fn retire_expired_attempt(
        tx: &mut IngressUowTransaction<'_>,
        obligation: &SendObligation,
    ) -> Result<(), IngressUowError> {
        lock(tx, obligation).await?;
        tx.transaction_mut()
            .execute(&retire_sql(), obligation_params(obligation))
            .await?;
        Ok(())
    }

    /// [`Self::retire_expired_attempt`] inside a synchronous write closure.
    pub(crate) fn retire_expired_attempt_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
    ) -> Result<(), IngressUowError> {
        lock_in_write(tx, obligation)?;
        tx.execute(&retire_sql(), obligation_params(obligation))?;
        Ok(())
    }

    /// An SM append keeps custody even after its accepting socket disappears.
    /// Read it under the SAME canonical lock as a live claim; do not consult the
    /// in-memory SM registry from inside this transaction.
    pub(crate) async fn has_custody(
        tx: &mut IngressUowTransaction<'_>,
        obligation: &SendObligation,
    ) -> Result<bool, IngressUowError> {
        lock(tx, obligation).await?;
        let mut rows = tx
            .transaction_mut()
            .query(CUSTODY_SQL, obligation_params(obligation))
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// [`Self::has_custody`] inside a synchronous write closure.
    pub(crate) fn has_custody_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
    ) -> Result<bool, IngressUowError> {
        lock_in_write(tx, obligation)?;
        Ok(tx
            .query_one(CUSTODY_SQL, obligation_params(obligation))?
            .is_some())
    }

    pub(crate) async fn has_resource_receipt(
        tx: &mut IngressUowTransaction<'_>,
        obligation: &SendObligation,
    ) -> Result<bool, IngressUowError> {
        let mut rows = tx
            .transaction_mut()
            .query(RESOURCE_RECEIPT_SQL, obligation_params(obligation))
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// [`Self::has_resource_receipt`] inside a synchronous write closure.
    pub(crate) fn has_resource_receipt_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        obligation: &SendObligation,
    ) -> Result<bool, IngressUowError> {
        Ok(tx
            .query_one(RESOURCE_RECEIPT_SQL, obligation_params(obligation))?
            .is_some())
    }

    /// Commit this transition before queue invocation. A false result revokes
    /// permission to invoke, even if this process originally won the claim.
    pub async fn start(
        tx: &mut IngressUowTransaction<'_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        lock(tx, &lease.obligation).await?;
        Ok(tx
            .transaction_mut()
            .execute(&start_sql(ATTEMPTS, false), lease_params(lease))
            .await?
            == 1)
    }

    /// [`Self::start`] inside a synchronous write closure.
    pub(crate) fn start_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        lock_in_write(tx, &lease.obligation)?;
        Ok(tx.execute(&start_sql(ATTEMPTS, false), lease_params(lease))? == 1)
    }

    /// Record observed enqueue success while this token still owns the row.
    /// A takeover or offline handoff revokes it, including late completions.
    pub async fn complete(
        tx: &mut IngressUowTransaction<'_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        let (action, condition) = complete_transition();
        transition(tx, lease, &action, condition).await
    }

    /// [`Self::complete`] inside a synchronous write closure.
    pub(crate) fn complete_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        let (action, condition) = complete_transition();
        transition_in_write(tx, lease, &action, condition)
    }

    /// Caller must have positive evidence that this attempt never enqueued.
    /// Timeout, cancellation, and a lost reply are not such evidence.
    pub async fn release_proven_not_enqueued(
        tx: &mut IngressUowTransaction<'_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        let (action, condition) = release_transition(lease);
        transition(tx, lease, &action, condition).await
    }

    /// [`Self::release_proven_not_enqueued`] inside a synchronous write closure.
    pub(crate) fn release_proven_not_enqueued_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        lease: &SendLease,
    ) -> Result<bool, IngressUowError> {
        let (action, condition) = release_transition(lease);
        transition_in_write(tx, lease, &action, condition)
    }
}

const ATTEMPTS: &str = "ingress_send_attempts";
const CUSTODY_SQL: &str = "SELECT 1 FROM sm_ingress_appends WHERE message_key = ? AND receipt_kind = ? AND semantic_identity_hash = ? AND resource = ?";
const RESOURCE_RECEIPT_SQL: &str = "SELECT 1 FROM ingress_carbon_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND recipient = ?";

fn claim_ttl(owner: &NodeIdentity, duration: Duration) -> Result<i64, IngressUowError> {
    let ttl = i64::try_from(duration.as_millis())
        .ok()
        .filter(|ttl| *ttl > 0 && *ttl <= i64::MAX / 2)
        .ok_or(IngressUowError::InvalidSendLeaseDuration)?;
    if !owner.is_active() {
        return Err(IngressUowError::AuthorityStopped);
    }
    Ok(ttl)
}

/// What the observed state allows a claim to do.
enum ClaimPlan {
    /// Take the row, recording what the previous holder left behind.
    Take {
        recovered: bool,
        previously_started: bool,
    },
    /// Return this claim without writing.
    Return(SendClaim),
}

fn claim_plan(status: Option<SendAttemptStatus>) -> ClaimPlan {
    let take = |recovered, previously_started| ClaimPlan::Take {
        recovered,
        previously_started,
    };
    match status {
        Some(SendAttemptStatus::Leased) => ClaimPlan::Return(SendClaim::Busy),
        Some(SendAttemptStatus::Started) => ClaimPlan::Return(SendClaim::Ambiguous),
        Some(SendAttemptStatus::Completed) => ClaimPlan::Return(SendClaim::Completed),
        Some(SendAttemptStatus::ExpiredStarted) => take(true, true),
        Some(SendAttemptStatus::ExpiredLease) => take(true, false),
        None => take(false, false),
    }
}

fn new_lease(
    obligation: &SendObligation,
    owner: &NodeIdentity,
    recovered: bool,
    previously_started: bool,
) -> SendLease {
    SendLease {
        obligation: obligation.clone(),
        owner: owner.clone(),
        token: Uuid::new_v4(),
        recovered,
        previously_started,
    }
}

fn claim_sql() -> String {
    let (key, clock) = dialect_sql();
    format!(
        "INSERT INTO {ATTEMPTS} (message_key, kind, semantic_identity_hash, recipient, node_id, node_incarnation, lease_token, expires_at_ms, state, recovered) VALUES ({key}, ?, ?, ?, ?, ?, ?, {clock} + ?, 0, ?) ON CONFLICT (message_key, kind, semantic_identity_hash, recipient) DO UPDATE SET node_id = excluded.node_id, node_incarnation = excluded.node_incarnation, lease_token = excluded.lease_token, expires_at_ms = excluded.expires_at_ms, state = 0, recovered = excluded.recovered"
    )
}

fn claim_params(lease: &SendLease, ttl: i64) -> Vec<crate::db::Value> {
    crate::db_params![
        lease.obligation.message.to_storage().to_string(),
        lease.obligation.receipt.kind.to_storage(),
        lease.obligation.receipt.semantic_identity_hash.to_vec(),
        lease.obligation.recipient.to_string(),
        lease.owner.node_id.clone(),
        lease.owner.node_epoch.clone(),
        lease.token.to_string(),
        ttl,
        i64::from(lease.previously_started)
    ]
}

fn status_sql() -> String {
    let (key, clock) = dialect_sql();
    format!(
        "SELECT state, CASE WHEN expires_at_ms <= {clock} THEN 1 ELSE 0 END, recovered FROM {ATTEMPTS} WHERE message_key = {key} AND kind = ? AND semantic_identity_hash = ? AND recipient = ?"
    )
}

fn status_params(obligation: &SendObligation) -> Vec<crate::db::Value> {
    obligation_params(obligation)
}

/// The four columns that identify one resource's row.
fn obligation_params(obligation: &SendObligation) -> Vec<crate::db::Value> {
    crate::db_params![
        obligation.message.to_storage().to_string(),
        obligation.receipt.kind.to_storage(),
        obligation.receipt.semantic_identity_hash.to_vec(),
        obligation.recipient.to_string()
    ]
}

fn decode_status(row: Option<Row>) -> Result<Option<SendAttemptStatus>, IngressUowError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let state: i64 = row.get(0)?;
    let expired: i64 = row.get(1)?;
    let recovered: i64 = row.get(2)?;
    match state {
        0 if expired == 1 && recovered == 1 => Ok(Some(SendAttemptStatus::ExpiredStarted)),
        0 if expired == 1 => Ok(Some(SendAttemptStatus::ExpiredLease)),
        0 => Ok(Some(SendAttemptStatus::Leased)),
        1 if expired == 1 => Ok(Some(SendAttemptStatus::ExpiredStarted)),
        1 => Ok(Some(SendAttemptStatus::Started)),
        2 => Ok(Some(SendAttemptStatus::Completed)),
        _ => Err(IngressUowError::InvalidStoredSendAttempt),
    }
}

fn retire_sql() -> String {
    let (key, clock) = dialect_sql();
    format!(
        "DELETE FROM {ATTEMPTS} WHERE message_key = {key} AND kind = ? AND semantic_identity_hash = ? AND recipient = ? AND state IN (0, 1) AND expires_at_ms <= {clock}"
    )
}

fn complete_transition() -> (String, &'static str) {
    (format!("UPDATE {ATTEMPTS} SET state = 2"), "state = 1")
}

fn release_transition(lease: &SendLease) -> (String, &'static str) {
    let action = if lease.recovered && lease.previously_started {
        // A definite failure of THIS retry does not prove the older
        // unknown attempt failed. Retain the earlier start evidence.
        format!("UPDATE {ATTEMPTS} SET state = 1, expires_at_ms = 0")
    } else if lease.recovered {
        // Even a known uninvoked reservation must remain eligible for
        // offline handoff if its socket disappeared before the retry.
        format!("UPDATE {ATTEMPTS} SET state = 0, expires_at_ms = 0")
    } else {
        format!("DELETE FROM {ATTEMPTS}")
    };
    (action, "state IN (0, 1)")
}

fn dialect(_tx: &mut IngressUowTransaction<'_>) -> (&'static str, &'static str) {
    dialect_sql()
}

fn dialect_sql() -> (&'static str, &'static str) {
    {
        (
            "?",
            "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)",
        )
    }
}

async fn lock(
    tx: &mut IngressUowTransaction<'_>,
    obligation: &SendObligation,
) -> Result<(), IngressUowError> {
    if !CanonicalMessageRepository::lock(tx, obligation.message).await? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    Ok(())
}

fn lock_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    obligation: &SendObligation,
) -> Result<(), IngressUowError> {
    if !CanonicalMessageRepository::lock_in_write(tx, obligation.message)? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    Ok(())
}

fn transition_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    lease: &SendLease,
    action: &str,
    condition: &str,
) -> Result<bool, IngressUowError> {
    lock_in_write(tx, &lease.obligation)?;
    Ok(tx.execute(&transition_sql(action, condition), lease_params(lease))? == 1)
}

async fn transition(
    tx: &mut IngressUowTransaction<'_>,
    lease: &SendLease,
    action: &str,
    condition: &str,
) -> Result<bool, IngressUowError> {
    lock(tx, &lease.obligation).await?;
    let sql = transition_sql(action, condition);
    Ok(tx
        .transaction_mut()
        .execute(&sql, lease_params(lease))
        .await?
        == 1)
}

fn transition_sql(action: &str, condition: &str) -> String {
    let key = "?";
    format!(
        "{action} WHERE message_key = {key} AND kind = ? AND semantic_identity_hash = ? AND recipient = ? AND node_id = ? AND node_incarnation = ? AND lease_token = ? AND {condition}"
    )
}

fn start_sql(attempts: &str, fresh: bool) -> String {
    let clock = database_clock();
    let action =
        format!("UPDATE {attempts} SET state = 1, expires_at_ms = {clock} + {STARTED_GRACE_MS}");
    let fresh_condition = if fresh { " AND recovered = 0" } else { "" };
    transition_sql(
        &action,
        &format!("state = 0 AND expires_at_ms > {clock}{fresh_condition}"),
    )
}

fn lease_params(lease: &SendLease) -> Vec<crate::db::Value> {
    crate::db_params![
        lease.obligation.message.to_storage().to_string(),
        lease.obligation.receipt.kind.to_storage(),
        lease.obligation.receipt.semantic_identity_hash.to_vec(),
        lease.obligation.recipient.to_string(),
        lease.owner.node_id.clone(),
        lease.owner.node_epoch.clone(),
        lease.token.to_string()
    ]
}

#[cfg(test)]
#[path = "send_attempts_tests.rs"]
mod tests;
