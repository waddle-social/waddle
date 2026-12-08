//! Keep a frozen invitation's live fanout mutually exclusive with its fallback.
use jid::FullJid;
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, PendingDeliveryMutation};
use waddle_xmpp::pending_delivery::{
    InsertOutcome, PendingPayload, PendingRow, PendingRowId, QuotaPolicy,
};
use waddle_xmpp::Stanza;

use crate::db::WriteTransaction;
use crate::ingress::append_authority::AppendAuthority;
use crate::ingress::decision::IngressDecision;
use crate::ingress::live_delivery;
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    settle_recorded_in_write, ArchiveDispatchRepository, CanonicalMessageRepository,
    EffectIntentRepository, EffectReceiptRepository, IngressUowError, PendingReceiptRepository,
    SendAttemptRepository, SendObligation, Settle,
};
use crate::server::routes::interpret::effects::invite::MucUserRoute;
use crate::server::routes::interpret::effects::{EffectOutcome, SettledCompletion, SettledOutcome};
use crate::server::routes::interpret::{
    deliver_frozen_invitation_resource, Deps, FullJidDeliveryOutcome, SmIngressAppendContext,
};

/// How long a command waits for the tenant's writer before it gives up and
/// never runs: the lock bound each of this effect's transactions was opened
/// with.
const WRITER_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
enum StoreError {
    #[error(transparent)]
    Ingress(#[from] IngressUowError),
    #[error(transparent)]
    Pending(#[from] waddle_xmpp::pending_delivery::storage::PendingStorageError),
}

#[derive(Clone)]
struct Invitation {
    key: MessageKey,
    evidence: [IngressEffectIntent; 2],
    context: SmIngressAppendContext,
}

enum Prepared {
    Pending(Box<Invitation>),
    Settled(Vec<IngressEffectIntent>),
}

enum Finished {
    Settled(Vec<IngressEffectIntent>),
    Uncertain,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static PAUSE_BEFORE_INVITATION_SETTLEMENT: (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
}

pub(super) async fn execute(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    route: &MucUserRoute,
    deps: &Deps<'_>,
) -> EffectOutcome {
    // A tenant with its own services is served from its own storage; one on
    // the deployment's shared objects keeps the dependency-supplied storage.
    let own_storage = deps.web_socket_state.and_then(|state| {
        state
            .runtime_of(&route.recipient)
            .filter(|runtime| runtime.has_own_services())
            .and_then(|runtime| runtime.pending_delivery_storage())
    });
    let shared_storage = deps
        .web_socket_state
        .map(|state| state.pending_delivery_storage_of(&route.recipient));
    let Some(storage) = own_storage
        .as_ref()
        .or(deps.pending_delivery_storage)
        .or(shared_storage.as_ref())
    else {
        return EffectOutcome::Unavailable;
    };
    let result = execute_inner(uow, decision, index, route, deps, storage.quota_policy()).await;
    match result {
        Ok(Finished::Settled(persisted)) => settled(persisted, SettledCompletion::Complete),
        Ok(Finished::Uncertain) => settled(Vec::new(), SettledCompletion::Uncertain),
        Err(error) => {
            // A failed/unknown database outcome cannot prove delivery failed,
            // so it must never revoke membership or remove the invitation.
            tracing::warn!(%error, "invitation delivery remains unresolved");
            settled(Vec::new(), SettledCompletion::Uncertain)
        }
    }
}

async fn execute_inner(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    route: &MucUserRoute,
    deps: &Deps<'_>,
    quota: QuotaPolicy,
) -> Result<Finished, StoreError> {
    check_stop(deps)?;
    let invitation = match prepare(uow, decision, index, route).await? {
        Prepared::Settled(persisted) => return Ok(Finished::Settled(persisted)),
        Prepared::Pending(invitation) => invitation,
    };
    let stanza = Stanza::Message(*route.message.clone());
    let mut uncertain = false;
    for resource in &route.resources {
        check_stop(deps)?;
        let mut immediate = deps.clone();
        immediate.ingress_delivery_uow = Some(uow.clone());
        immediate.ingress_append_context = Some(invitation.context.clone());
        let outcome = deliver_frozen_invitation_resource(&immediate, resource, &stanza).await;
        uncertain |= outcome == FullJidDeliveryOutcome::MaybeCommitted;
    }
    check_stop(deps)?;
    #[cfg(test)]
    if let Ok((entered, resume)) = PAUSE_BEFORE_INVITATION_SETTLEMENT.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    check_stop(deps)?;
    finish(uow, &invitation, route, quota, uncertain).await
}

/// End a command's transaction by how its store went: it commits with its
/// value, and a pending-storage refusal rolls it back and is returned as the
/// value's own error, as it was when the dropped transaction rolled back.
fn settle<T>(
    stored: Result<T, StoreError>,
) -> Result<
    Settle<Result<T, waddle_xmpp::pending_delivery::storage::PendingStorageError>>,
    IngressUowError,
> {
    match stored {
        Ok(value) => Ok(Settle::Commit(Ok(value))),
        Err(StoreError::Pending(error)) => Ok(Settle::Rollback(Err(error))),
        Err(StoreError::Ingress(error)) => Err(error),
    }
}

/// The frozen inputs of the preparation, owned so the writer closure can
/// carry them.
struct Preparation {
    key: MessageKey,
    evidence: [IngressEffectIntent; 2],
    receipts: Vec<crate::ingress::decision::EffectReceiptKey>,
    message: Box<xmpp_parsers::message::Message>,
    fallback_id: PendingRowId,
    received_at: chrono::DateTime<chrono::Utc>,
    occupant_id_secret: Option<waddle_xmpp::xep::xep0421::OccupantIdSecret>,
}

async fn prepare(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    route: &MucUserRoute,
) -> Result<Prepared, StoreError> {
    let key = decision
        .message_key
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let route_identity = route
        .route_identity
        .clone()
        .ok_or(IngressUowError::EffectIntentConflict)?;
    // The exact immutable route and fallback identity authorize this arm, and
    // both sinks must use the same typed message. Generated room payloads are
    // additionally reconstructed from frozen source and ledger state below.
    if route.fallback.recipient != route.recipient
        || !matches!(&route.fallback.payload, PendingPayload::Transient(message) if message == &route.message)
        || route.message.to.as_ref() != Some(&route.recipient.clone().into())
        || route.message.from.is_none()
        || route
            .resources
            .iter()
            .any(|resource| resource.to_bare() != route.recipient)
    {
        return Err(IngressUowError::EffectIntentConflict.into());
    }
    let mut evidence = [
        IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: route.recipient.clone(),
            fanout: route.resources.clone(),
            route_identity,
        },
        IngressEffectIntent::PendingDelivery {
            mutation: PendingDeliveryMutation::Transient {
                recipient: route.recipient.clone(),
                row_id: route.fallback.id.clone(),
            },
        },
    ];
    for intent in &mut evidence {
        // The durable codec sorts and deduplicates resource sets. Compare its
        // canonical representation without making caller iteration order part
        // of an invitation's delivery authority.
        *intent = intent
            .with_encoded_v1(IngressEffectIntent::decode_v1)
            .map_err(IngressUowError::from)?
            .map_err(IngressUowError::from)?;
    }
    let frozen = Preparation {
        key,
        evidence,
        receipts: decision.external_receipts[index].clone(),
        message: route.message.clone(),
        fallback_id: route.fallback.id.clone(),
        received_at: route.fallback.original_receipt_at,
        occupant_id_secret: uow.occupant_id_secret().cloned(),
    };
    // One write transaction with no await while the writer is held.
    uow.write_command(WRITER_ACQUISITION, move |write| {
        settle(prepare_in_write(write.transaction_mut(), &frozen))
    })
    .await?
    .map_err(StoreError::Pending)
}

fn prepare_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Preparation,
) -> Result<Prepared, StoreError> {
    let Preparation {
        key,
        evidence,
        receipts,
        message,
        fallback_id,
        received_at,
        occupant_id_secret,
    } = frozen;
    let key = *key;
    let recorded = EffectIntentRepository::load_in_write(tx, key)?;
    for intent in evidence {
        if !recorded.contains(intent) || !receipts.contains(&crate::ingress::receipt_key(intent)?) {
            return Err(IngressUowError::EffectIntentConflict.into());
        }
    }
    let receipt = crate::ingress::receipt_key(&evidence[0])?;
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    if let Some(expected) = crate::ingress::invitation_authority::recorded_message(
        &envelope,
        &recorded,
        &receipt,
        occupant_id_secret.as_ref(),
    )? {
        if !crate::ingress::append_authority::same_message_content(&expected, message) {
            return Err(IngressUowError::EffectIntentConflict.into());
        }
    }
    let archive_positions = ArchiveDispatchRepository::positions_in_write(tx, key, &receipt)?;
    let invitation = Invitation {
        key,
        evidence: evidence.clone(),
        context: SmIngressAppendContext {
            message_key: key,
            receipt,
            received_at: Some(*received_at),
            archive_positions,
            dispatch_stream: None,
            authority: AppendAuthority::Verified,
        },
    };
    if already_resolved_in_write(tx, &invitation, fallback_id)? {
        return Ok(Prepared::Settled(settle_pair_in_write(tx, &invitation)?));
    }
    Ok(Prepared::Pending(Box::new(invitation)))
}

/// The frozen inputs of the settlement, owned so the writer closure can
/// carry them.
struct Finishing {
    invitation: Invitation,
    resources: Vec<FullJid>,
    fallback: PendingRow,
    quota: QuotaPolicy,
    uncertain: bool,
}

async fn finish(
    uow: &IngressUnitOfWork,
    invitation: &Invitation,
    route: &MucUserRoute,
    quota: QuotaPolicy,
    uncertain: bool,
) -> Result<Finished, StoreError> {
    let frozen = Finishing {
        invitation: invitation.clone(),
        resources: route.resources.clone(),
        fallback: route.fallback.clone(),
        quota,
        uncertain,
    };
    // One write transaction with no await while the writer is held.
    uow.write_command(WRITER_ACQUISITION, move |write| {
        settle(finish_in_write(write.transaction_mut(), &frozen))
    })
    .await?
    .map_err(StoreError::Pending)
}

/// How the live attempts of the invitation's resources stand.
#[derive(Default)]
struct ResourceStates {
    accepted: usize,
    blocked: bool,
    expired_ambiguity: bool,
}

fn resource_states_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    invitation: &Invitation,
    resources: &[FullJid],
) -> Result<ResourceStates, IngressUowError> {
    let mut states = ResourceStates::default();
    for recipient in resources {
        let obligation = SendObligation {
            message: invitation.key,
            receipt: invitation.context.receipt.clone(),
            recipient: recipient.clone(),
        };
        states.expired_ambiguity |=
            SendAttemptRepository::has_expired_attempt_in_write(tx, &obligation)?;
        match live_delivery::delivery_status_in_write(tx, &obligation)? {
            Some(FullJidDeliveryOutcome::Delivered | FullJidDeliveryOutcome::QueuedDetached) => {
                states.accepted += 1;
            }
            Some(_) => states.blocked = true,
            None => {}
        }
    }
    Ok(states)
}

fn finish_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frozen: &Finishing,
) -> Result<Finished, StoreError> {
    let Finishing {
        invitation,
        resources,
        fallback,
        quota,
        uncertain,
    } = frozen;
    // Take the same canonical lock as live claims before inspecting any
    // resource, including the absent-row case. Keep it through fallback and
    // pair settlement, so no live attempt can race a pending insertion.
    EffectIntentRepository::load_in_write(tx, invitation.key)?;
    if already_resolved_in_write(tx, invitation, &fallback.id)? {
        return Ok(Finished::Settled(settle_pair_in_write(tx, invitation)?));
    }
    let states = resource_states_in_write(tx, invitation, resources)?;
    if states.accepted > 0 && states.accepted == resources.len() {
        return Ok(Finished::Settled(settle_pair_in_write(tx, invitation)?));
    }
    // Bound unknown outcomes before whole-invitation fallback. Once an old
    // start expires, pending custody may duplicate an already accepted sibling;
    // it must not leave the missing resource unresolved indefinitely.
    if (states.accepted > 0 && !states.expired_ambiguity) || states.blocked || *uncertain {
        return Ok(Finished::Uncertain);
    }
    let inserted = PendingReceiptRepository::insert_in_write(tx, fallback, *quota)?;
    if inserted == InsertOutcome::QuotaExceeded {
        // Canonical acceptance already authorized the membership and ledger.
        // Their best-effort rollback is neither durable nor generation-fenced:
        // terminal receipts followed by compensation can strand authorization
        // on a crash, while replaying compensation can revoke a newer grant.
        // Keep delivery retryable until quota is available, just as for an
        // uncertain send. Do not report a terminal refusal or roll back grants.
        return Ok(Finished::Uncertain);
    }
    // A retired recipient's store keeps nothing, now or later
    // (`InsertOutcome::RecipientRetired`): the invitation is settled
    // without a row, as no retry could store it.
    for recipient in resources {
        SendAttemptRepository::retire_expired_attempt_in_write(
            tx,
            &SendObligation {
                message: invitation.key,
                receipt: invitation.context.receipt.clone(),
                recipient: recipient.clone(),
            },
        )?;
    }
    Ok(Finished::Settled(settle_pair_in_write(tx, invitation)?))
}

fn already_resolved_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    invitation: &Invitation,
    fallback_id: &PendingRowId,
) -> Result<bool, StoreError> {
    for intent in &invitation.evidence {
        let receipt = crate::ingress::receipt_key(intent)?;
        if EffectReceiptRepository::contains_in_write(
            tx,
            invitation.key,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )? {
            return Ok(true);
        }
    }
    // Repair an older insert-before-receipt crash before attempting any live
    // delivery. New fallback inserts and both receipts now commit together.
    Ok(PendingReceiptRepository::contains_in_write(
        tx,
        fallback_id,
    )?)
}

fn settle_pair_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    invitation: &Invitation,
) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
    let persisted = settle_recorded_in_write(tx, invitation.key, &invitation.evidence)?;
    if !invitation
        .evidence
        .iter()
        .all(|intent| persisted.contains(intent))
    {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(persisted)
}

fn check_stop(deps: &Deps<'_>) -> Result<(), IngressUowError> {
    if deps
        .ingress_delivery_stop
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        Err(IngressUowError::AuthorityStopped)
    } else {
        Ok(())
    }
}

fn settled(persisted: Vec<IngressEffectIntent>, completion: SettledCompletion) -> EffectOutcome {
    EffectOutcome::Settled(SettledOutcome {
        refusal: None,
        persisted,
        completion,
        detached: None,
    })
}
