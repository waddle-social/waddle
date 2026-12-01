//! The origin's gate on its XEP-0198 handled count for a groupchat stanza
//! whose room is owned by another node.
//!
//! The origin's commit leaves such a stanza out of the handled count (see
//! [`PendingRoomAcceptance`]). This module decides when it may join it. The
//! only proof is the owner's durable decision, read from the database: the
//! mailbox entry's disposition, checked against `owner_decision` on the
//! canonical message and, for a refusal, the rejection child. A relay reply,
//! a relay failure, a hint or a timeout proves nothing, so the same lookup
//! serves a lost reply and an indeterminate owner commit.
//!
//! [`watch_room_acceptance`] is the hook a connection calls after such a
//! commit. It settles the stanza's reserved inbound slot exactly once: with a
//! completion when the owner's decision was read and consumed, or by
//! withholding it when no decision can be proven within the budget.

use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use waddle_xmpp::ingress::mailbox::{
    MailboxEntryDisposition, MailboxOperationKey, MailboxOwnerDecision,
};

use super::decision::PendingRoomAcceptance;
use super::IngressAuthority;
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    CanonicalMessageRepository, IngressUowError, IngressUowTransaction, LockedMailboxLane,
    MailboxRepository, RoomOwnerDecision,
};

/// Why a pending acceptance can never be proven by this origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RoomAcceptanceUnresolved {
    #[error("the mailbox entry is gone")]
    EntryMissing,
    #[error("the mailbox entry carries a room request, not a room acceptance")]
    NotARoomAcceptance,
    #[error("the mailbox entry is dead-lettered and awaits operator repair")]
    DeadLettered,
    #[error("the entry's decision and the canonical owner decision disagree")]
    EvidenceMismatch,
    #[error("the origin's stream claim was superseded")]
    OriginSuperseded,
    #[error("no owner decision was recorded within the budget")]
    BudgetExhausted,
    #[error("the ingress authority stopped")]
    AuthorityStopped,
}

/// One authoritative read of a pending acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomAcceptancePoll {
    /// The owner has not decided.
    Pending,
    /// The owner's decision was read, verified and consumed.
    Decided(MailboxOwnerDecision),
    Unresolved(RoomAcceptanceUnresolved),
}

/// How long and how often the origin looks for the owner's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomAcceptanceWatch {
    pub budget: Duration,
    pub first_interval: Duration,
    pub max_interval: Duration,
}

impl Default for RoomAcceptanceWatch {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(60),
            first_interval: Duration::from_millis(25),
            max_interval: Duration::from_millis(500),
        }
    }
}

/// Read the owner's decision for `pending` and, when one is recorded,
/// consume the entry in the same transaction.
///
/// The entry is read first without a lock. A decided entry is then verified
/// under the lane and canonical locks: `owner_decision` must record the same
/// decision, and a refusal must have its rejection child. Only then is the
/// entry consumed. Any other combination is reported as unresolved, never as
/// a decision.
pub async fn resolve_room_acceptance(
    uow: &IngressUnitOfWork,
    pending: &PendingRoomAcceptance,
) -> Result<RoomAcceptancePoll, IngressUowError> {
    use crate::ingress_uow::MailboxError;
    let mut tx = uow
        .begin_with_timeouts(Duration::from_millis(250), Duration::from_millis(500))
        .await?;
    let Some(entry) = MailboxRepository::lookup(&mut tx, pending.operation).await? else {
        return Ok(RoomAcceptancePoll::Unresolved(
            RoomAcceptanceUnresolved::EntryMissing,
        ));
    };
    let decision = match entry.disposition {
        MailboxEntryDisposition::Pending if entry.dead_letter.is_some() => {
            return Ok(RoomAcceptancePoll::Unresolved(
                RoomAcceptanceUnresolved::DeadLettered,
            ));
        }
        MailboxEntryDisposition::Pending => return Ok(RoomAcceptancePoll::Pending),
        MailboxEntryDisposition::OwnerAccepted => MailboxOwnerDecision::Accepted,
        MailboxEntryDisposition::OwnerRejected => MailboxOwnerDecision::Rejected,
        MailboxEntryDisposition::Consumed(decision) => decision,
    };
    let lane =
        match MailboxRepository::lock_lane_for_origin(&mut tx, entry.lane, pending.origin_epoch)
            .await
        {
            Ok(lane) => lane,
            Err(IngressUowError::Mailbox(MailboxError::StaleFence(_))) => {
                return Ok(RoomAcceptancePoll::Unresolved(
                    RoomAcceptanceUnresolved::OriginSuperseded,
                ));
            }
            Err(error) => return Err(error),
        };
    if let Some(reason) =
        consume_proven_decision(&mut tx, &lane, pending.operation, decision).await?
    {
        return Ok(RoomAcceptancePoll::Unresolved(reason));
    }
    tx.commit().await?;
    Ok(RoomAcceptancePoll::Decided(decision))
}

/// Consume a decided entry once the canonical message proves the same
/// decision. The caller holds the entry's lane; this locks the canonical
/// message, requires `owner_decision` to record `decision` (and a refusal to
/// have its rejection child, an acceptance to have none) and only then marks
/// the entry consumed. `Some` names why the decision is not proven; nothing
/// is written in that case.
pub(super) async fn consume_proven_decision(
    tx: &mut IngressUowTransaction<'_>,
    lane: &LockedMailboxLane,
    operation: MailboxOperationKey,
    decision: MailboxOwnerDecision,
) -> Result<Option<RoomAcceptanceUnresolved>, IngressUowError> {
    let Some(key) = operation.message_key() else {
        return Ok(Some(RoomAcceptanceUnresolved::NotARoomAcceptance));
    };
    if !CanonicalMessageRepository::lock(tx, key).await? {
        return Ok(Some(RoomAcceptanceUnresolved::EntryMissing));
    }
    let recorded = CanonicalMessageRepository::room_owner_state(tx, key)
        .await?
        .and_then(|state| state.decision);
    let rejection_child = CanonicalMessageRepository::rejection_child(tx, key).await?;
    let proven = match (decision, recorded) {
        (MailboxOwnerDecision::Accepted, Some(RoomOwnerDecision::Accepted)) => {
            rejection_child.is_none()
        }
        (MailboxOwnerDecision::Rejected, Some(RoomOwnerDecision::Rejected)) => {
            rejection_child.is_some()
        }
        _ => false,
    };
    if !proven {
        return Ok(Some(RoomAcceptanceUnresolved::EvidenceMismatch));
    }
    MailboxRepository::consume(tx, lane, operation).await?;
    Ok(None)
}

/// Look for the owner's decision until it is read, proven impossible, or the
/// budget ends. A storage failure is retried: it is not evidence either way.
pub async fn await_room_acceptance(
    uow: &IngressUnitOfWork,
    pending: &PendingRoomAcceptance,
    watch: RoomAcceptanceWatch,
    stopped: impl Fn() -> bool,
) -> Result<MailboxOwnerDecision, RoomAcceptanceUnresolved> {
    let deadline = tokio::time::Instant::now() + watch.budget;
    let mut interval = watch.first_interval;
    loop {
        if stopped() {
            return Err(RoomAcceptanceUnresolved::AuthorityStopped);
        }
        match resolve_room_acceptance(uow, pending).await {
            Ok(RoomAcceptancePoll::Decided(decision)) => return Ok(decision),
            Ok(RoomAcceptancePoll::Unresolved(reason)) => return Err(reason),
            Ok(RoomAcceptancePoll::Pending) | Err(_) => {}
        }
        if tokio::time::Instant::now() + interval > deadline {
            return Err(RoomAcceptanceUnresolved::BudgetExhausted);
        }
        tokio::time::sleep(interval).await;
        interval = (interval * 2).min(watch.max_interval);
    }
}

/// Where an origin sends its wake-up after appending a mailbox entry. A hint
/// is best effort and proves nothing; the target's poller is the authority.
pub trait MailboxHintSink: Send + Sync {
    fn hint(&self, target: waddle_xmpp::ownership::NodeIdentity);
}

impl IngressAuthority {
    /// Bind where this node's origin commits send their mailbox hints. Bound
    /// once, when clustering wires its relay; without it no hint is sent and
    /// the target's poller still finds the entry.
    pub fn bind_mailbox_hints(&self, hints: Arc<dyn MailboxHintSink>) {
        if self.mailbox_hints.set(hints).is_err() {
            tracing::error!("mailbox hint sink bound more than once; keeping the first");
        }
    }
}
