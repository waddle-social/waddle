//! Replace a timed-out direct-send obligation with durable offline custody.
//!
//! A lost socket acknowledgement can make this duplicate a delivered copy. The
//! transaction records real pending custody, never a successful socket send.
use crate::ingress::decision::EffectReceiptKey;
use jid::FullJid;
use sha2::{Digest, Sha256};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};
use waddle_xmpp::pending_delivery::{
    InsertOutcome, PendingPayload, PendingRow, PendingRowId, QuotaPolicy,
};
use waddle_xmpp::protocol::dm_routing::{classify_dm_intake, OnlineResources, PendingDecision};
use waddle_xmpp::protocol::Blocklist;

use crate::db::WriteTransaction;
use crate::ingress::recorded::RouteProgress;
use crate::ingress::recovery_rebuild;
use crate::ingress_substrate::MessageEnvelope;
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    settle_recorded_in_write, ArchiveDispatchRepository, ArchivedPendingCustody,
    CanonicalMessageRepository, DeliveryProgressRepository, EffectIntentRepository,
    EffectReceiptRepository, IngressUowError, PendingReceiptRepository, RecoveryReceiptRepository,
    SendAttemptRepository, SendAttemptStatus, SendObligation, Settle,
};
use crate::server::routes::interpret::Deps;

/// How long a handoff waits for the tenant's writer before it gives up and
/// never runs: the lock bound this effect's transaction was opened with.
const WRITER_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub(super) enum HandoffError {
    #[error(transparent)]
    Ingress(#[from] IngressUowError),
    #[error(transparent)]
    Pending(#[from] waddle_xmpp::pending_delivery::storage::PendingStorageError),
}

/// `Some` proves the recipient-wide route was settled. The aggregate receipt
/// survives pending-row consumption and prevents a sibling from inserting a
/// second bare-JID offline copy. It does not assert a successful socket send.
pub(super) async fn handoff(
    uow: &IngressUnitOfWork,
    deps: &Deps<'_>,
    key: MessageKey,
    progress: &RouteProgress,
    resource: &FullJid,
) -> Result<Option<Vec<IngressEffectIntent>>, HandoffError> {
    let recipient = resource.to_bare();
    let Some(storage) = deps.pending_of(&recipient) else {
        return Ok(None);
    };
    // Policy I/O must precede the canonical write lock. A storage failure is
    // uncertainty, never permission to bypass the recipient's blocklist.
    let blocklist = match deps.blocking_of(&recipient) {
        Some(storage) => Blocklist::new(
            storage
                .list_blocked_jid_entries(&recipient)
                .await
                .map_err(IngressUowError::BlocklistUnavailable)?,
        ),
        None => Blocklist::default(),
    };
    let frozen = Frozen {
        key,
        progress: progress.clone(),
        resource: resource.clone(),
        blocklist,
        quota: storage.quota_policy(),
    };
    // One write transaction with no await while the writer is held. A handoff
    // the evidence does not allow (`None`) rolls back whatever it wrote.
    uow.write_command(WRITER_ACQUISITION, move |write| {
        Ok(match handoff_in_write(write.transaction_mut(), &frozen) {
            Ok(Some(settled)) => Settle::Commit(Ok(Some(settled))),
            Ok(None) => Settle::Rollback(Ok(None)),
            Err(HandoffError::Pending(error)) => Settle::Rollback(Err(error)),
            Err(HandoffError::Ingress(error)) => return Err(error),
        })
    })
    .await?
    .map_err(HandoffError::Pending)
}

/// The frozen inputs of one handoff, owned so the writer closure can carry
/// them.
struct Frozen {
    key: MessageKey,
    progress: RouteProgress,
    resource: FullJid,
    blocklist: Blocklist,
    quota: QuotaPolicy,
}

/// What the recorded evidence allows a handoff to do.
enum Eligibility {
    /// The evidence does not allow custody; nothing may be written.
    Declined,
    /// A receipt already settled the whole route.
    Settled(Box<IngressEffectIntent>),
    Eligible(Box<Eligible>),
}

struct Eligible {
    intent: IngressEffectIntent,
    intents: Vec<IngressEffectIntent>,
    envelope: MessageEnvelope,
    obligation: SendObligation,
}

fn handoff_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Frozen,
) -> Result<Option<Vec<IngressEffectIntent>>, HandoffError> {
    let eligible = match eligibility_in_write(tx, frozen)? {
        Eligibility::Declined => return Ok(None),
        Eligibility::Settled(intent) => return Ok(Some(vec![*intent])),
        Eligibility::Eligible(eligible) => eligible,
    };
    if !custody_in_write(tx, frozen, &eligible)? {
        return Ok(None);
    }
    for sibling in &frozen.progress.fanout {
        SendAttemptRepository::retire_expired_attempt_in_write(
            tx,
            &sibling_obligation(&eligible.obligation, sibling),
        )?;
    }
    Ok(Some(settle_recorded_in_write(
        tx,
        frozen.key,
        &[eligible.intent],
    )?))
}

fn sibling_obligation(obligation: &SendObligation, sibling: &FullJid) -> SendObligation {
    SendObligation {
        recipient: sibling.clone(),
        ..obligation.clone()
    }
}

/// Whether the recorded route, receipts, attempts and progress allow this
/// resource's expired send to be replaced by offline custody.
fn eligibility_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Frozen,
) -> Result<Eligibility, HandoffError> {
    let Frozen {
        key,
        progress,
        resource,
        ..
    } = frozen;
    let key = *key;
    let intents = EffectIntentRepository::load_in_write(tx, key)?;
    // Fanout is a semantic set. Canonicalize the offered typed evidence using
    // the same durable codec before comparing it to the recorded authority.
    let intent = progress
        .settle_evidence()
        .with_encoded_v1(IngressEffectIntent::decode_v1)
        .map_err(IngressUowError::from)?
        .map_err(IngressUowError::from)?;
    if crate::ingress::receipt_key(&intent)? != progress.receipt {
        return Err(IngressUowError::EffectIntentConflict.into());
    }
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    if !intents.contains(&intent)
        || !progress.fanout.contains(resource)
        || !recovery_rebuild::rebuildable_direct_route(&envelope, &intents, &intent)
    {
        return Ok(Eligibility::Declined);
    }
    if EffectReceiptRepository::contains_in_write(
        tx,
        key,
        progress.receipt.kind,
        &progress.receipt.semantic_identity_hash,
    )? {
        // A policy discard or another executor may settle the whole route
        // without recording per-resource delivery. Its receipt is authoritative.
        return Ok(Eligibility::Settled(Box::new(intent)));
    }
    let obligation = SendObligation {
        message: key,
        receipt: progress.receipt.clone(),
        recipient: resource.clone(),
    };
    if !handoff_allowed_in_write(tx, frozen, &obligation)? {
        return Ok(Eligibility::Declined);
    }
    Ok(Eligibility::Eligible(Box::new(Eligible {
        intent,
        intents,
        envelope,
        obligation,
    })))
}

fn handoff_allowed_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Frozen,
    obligation: &SendObligation,
) -> Result<bool, IngressUowError> {
    let Frozen {
        key,
        progress,
        resource,
        ..
    } = frozen;
    if !matches!(
        SendAttemptRepository::status_in_write(tx, obligation)?,
        Some(SendAttemptStatus::ExpiredStarted | SendAttemptStatus::ExpiredLease)
    ) || SendAttemptRepository::has_custody_in_write(tx, obligation)?
    {
        return Ok(false);
    }
    if DeliveryProgressRepository::load_in_write(tx, *key, &progress.receipt)?.contains(resource)
        || SendAttemptRepository::has_resource_receipt_in_write(tx, obligation)?
    {
        return Ok(false);
    }
    // Offline storage is recipient-wide. Do not hand off while any sibling
    // holds active sink authority, even if this resource's own lease expired.
    // The canonical lock protects this entire scan and the final settlement.
    for sibling in &progress.fanout {
        if matches!(
            SendAttemptRepository::status_in_write(tx, &sibling_obligation(obligation, sibling))?,
            Some(SendAttemptStatus::Leased | SendAttemptStatus::Started)
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Store the pending copy the normal offline classifier allows and pin its
/// archive custody. `false` leaves the original send obligation unresolved.
fn custody_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Frozen,
    eligible: &Eligible,
) -> Result<bool, HandoffError> {
    let Frozen {
        key,
        progress,
        resource,
        blocklist,
        quota,
    } = frozen;
    let key = *key;
    let Eligible {
        intents, envelope, ..
    } = eligible;
    let recipient = resource.to_bare();
    let routing = classify_dm_intake(envelope.message(), &OnlineResources::empty(), blocklist);
    let payload = match routing.pending {
        PendingDecision::Archived => {
            let Some(stanza_id) = intents.iter().find_map(|intent| match intent {
                IngressEffectIntent::ArchiveAuthoritative {
                    archive, stanza_id, ..
                } if archive == &recipient => Some(stanza_id.clone()),
                _ => None,
            }) else {
                return Ok(false);
            };
            PendingPayload::Archived(stanza_id)
        }
        PendingDecision::Transient => PendingPayload::Transient(Box::new(
            crate::ingress::recorded::delivery_message(envelope, &recipient, intents),
        )),
        // The normal offline classifier forbids storage (including a
        // newly blocked sender or no-store). Resolve by that policy; do
        // not retain the message indefinitely or fabricate an enqueue.
        PendingDecision::None => return Ok(true),
    };
    let row = PendingRow {
        id: pending_id(key, &progress.receipt),
        recipient,
        original_receipt_at: CanonicalMessageRepository::created_at_in_write(tx, key)?,
        payload,
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let existing_custody = match &row.payload {
        PendingPayload::Archived(stanza_id) => {
            PendingReceiptRepository::archived_custody_in_write(tx, &row.recipient, stanza_id)?
        }
        PendingPayload::Transient(_) => None,
    };
    let inserted = if existing_custody.is_none() {
        PendingReceiptRepository::insert_in_write(tx, &row, *quota)?
    } else {
        InsertOutcome::Inserted
    };
    if inserted == InsertOutcome::QuotaExceeded {
        // Preserve authority for retry; there is no durable custody.
        return Ok(false);
    }
    // A retired recipient's store keeps nothing, now or later: the
    // message is resolved without custody, as one the classifier
    // forbids storing is, rather than retained for a retry that would
    // meet the same refusal.
    if inserted == InsertOutcome::Inserted && matches!(row.payload, PendingPayload::Archived(_)) {
        return Ok(pin_archived_in_write(
            tx,
            key,
            eligible,
            &row,
            existing_custody.as_ref(),
        )?);
    }
    // Archived rows remain unoutboxed. The existing pending-delivery
    // notification janitor applies normal push policy and retries.
    Ok(true)
}

/// Pin the archived copy beneath the original direct-route effect, and attach
/// the notification of custody that was already marked. `false` rolls the pin
/// back and preserves the original send obligation.
fn pin_archived_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    eligible: &Eligible,
    row: &PendingRow,
    existing_custody: Option<&ArchivedPendingCustody>,
) -> Result<bool, IngressUowError> {
    let physical_id = existing_custody
        .map(|custody| &custody.row_id)
        .unwrap_or(&row.id);
    if !ArchiveDispatchRepository::pin_pending_handoff_in_write(
        tx,
        key,
        &eligible.intent,
        row,
        physical_id,
    )? {
        return Ok(false);
    }
    // A marker is not proof of candidate acceptance or suppression.
    Ok(
        !existing_custody.is_some_and(|custody| custody.notification_outboxed)
            || RecoveryReceiptRepository::attach_existing_pending_notification_in_write(
                tx,
                key,
                &eligible.intent,
                &eligible.envelope,
                row,
            )?,
    )
}

pub(crate) fn pending_id(key: MessageKey, receipt: &EffectReceiptKey) -> PendingRowId {
    let mut hash = Sha256::new();
    hash.update(b"waddle-ingress-ambiguous-offline-v1");
    hash.update(key.to_storage().as_bytes());
    hash.update(receipt.kind.to_storage().to_be_bytes());
    hash.update(receipt.semantic_identity_hash);
    PendingRowId::new(hex::encode(hash.finalize()))
}

#[cfg(test)]
#[path = "execute_ambiguous_offline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "execute_ambiguous_notification_tests.rs"]
mod notification_tests;
