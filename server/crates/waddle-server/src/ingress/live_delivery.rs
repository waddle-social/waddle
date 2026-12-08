//! Durable exclusion immediately before a captured socket owner's synchronous enqueue.
//!
//! Unknown starts suppress retry for a bounded grace interval. The completion
//! row is delivery evidence even when the subsequent effect receipt is lost.
use crate::server::routes::websocket::handlers::message::dm_pin::DmPinMutation;
use crate::server::routes::websocket::DmPairKey;
use std::future::Future;
use std::time::Duration;

use jid::FullJid;
use tokio_util::sync::CancellationToken;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::ownership::NodeIdentity;
use waddle_xmpp::registry::BroadcastOutcome;
use waddle_xmpp::Stanza;

use super::identity::IngressAppendObligationRef;
use super::IngressAuthority;
use crate::db::WriteTransaction;
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    ArchiveDispatchRepository, CanonicalMessageRepository, DeliveryProgressRepository,
    EffectIntentRepository, EffectReceiptRepository, IngressUowError, IngressUowTransaction,
    SendAttemptRepository, SendAttemptStatus, SendClaim, SendLease, SendObligation, Settle,
};
use crate::server::routes::interpret::{FullJidDeliveryOutcome, SmIngressAppendContext};

const OPERATION_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a command waits for the tenant's writer before it gives up and
/// never runs: the lock bound each live-delivery transaction was opened with.
const WRITER_ACQUISITION: Duration = Duration::from_millis(100);
const LEASE_DURATION: Duration = Duration::from_secs(5);

/// What proves that a sealed room child still belongs to the occupant it was
/// frozen for when it is written to a sink.
///
/// The actor in `registry` checks the frozen occupancy in the turn that writes
/// the copy.
#[derive(Clone, Copy)]
pub(crate) struct RoomChildProof<'a> {
    pub registry: Option<
        &'a kameo::actor::ActorRef<waddle_xmpp::muc::room_registry_actor::RoomRegistryActor>,
    >,
}

impl IngressAuthority {
    /// Admitted execution keeps its parent admission guard and carries this
    /// token to the sink instead of reacquiring the writer-preferring lock.
    pub(crate) fn delivery_stop_token(&self) -> CancellationToken {
        self.force_stop.clone()
    }

    pub(crate) async fn live_delivery_status(
        &self,
        context: &SmIngressAppendContext,
        target: &FullJid,
    ) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
        bounded(Box::pin(async {
            let admission = self.admission.read().await;
            self.check_live_admission(*admission)?;
            live_delivery_status(&self.uow, Some(&self.force_stop), context, target).await
        }))
        .await
    }

    #[cfg(test)]
    pub(crate) async fn accept_live_delivery(
        &self,
        context: &SmIngressAppendContext,
        target: &FullJid,
        stanza: &Stanza,
        enqueue: impl FnOnce() -> BroadcastOutcome,
    ) -> FullJidDeliveryOutcome {
        let result = bounded(Box::pin(async {
            let admission = self.admission.read().await;
            Box::pin(accept_live_delivery_inner(
                &self.uow,
                context,
                target,
                stanza,
                || async { Ok(enqueue()) },
                false,
                self.admission_check(*admission),
            ))
            .await
        }))
        .await;
        report_outcome(result, context, target)
    }

    pub(crate) async fn accept_live_delivery_guarded(
        &self,
        context: &SmIngressAppendContext,
        target: &FullJid,
        stanza: &Stanza,
        proof: RoomChildProof<'_>,
        enqueue: impl FnOnce() -> BroadcastOutcome + Send + 'static,
    ) -> FullJidDeliveryOutcome {
        let stopped = self.force_stop.clone();
        let cancelled = self.cancellation.clone();
        let enqueue = move || {
            if stopped.is_cancelled() || cancelled.is_cancelled() {
                BroadcastOutcome::NotConnected
            } else {
                enqueue()
            }
        };
        let result = bounded(Box::pin(async {
            let admission = self.admission.read().await;
            self.check_live_admission(*admission)?;
            accept_live_delivery_guarded_inner(
                &self.uow,
                context,
                target,
                stanza,
                proof,
                enqueue,
                self.admission_check(*admission),
            )
            .await
        }))
        .await;
        report_outcome(result, context, target)
    }

    /// What a live delivery re-checks between its transactions, owned so the
    /// check can also run inside a writer-thread command.
    fn admission_check(&self, admitted: bool) -> Admission {
        Admission {
            admitted,
            cancellation: Some(self.cancellation.clone()),
            stop: Some(self.force_stop.clone()),
        }
    }

    fn check_live_admission(&self, admitted: bool) -> Result<(), IngressUowError> {
        if !admitted || self.cancellation.is_cancelled() || self.force_stop.is_cancelled() {
            Err(IngressUowError::AuthorityStopped)
        } else {
            Ok(())
        }
    }
}

/// Consult durable acceptance before checking whether the former socket still
/// exists. A lost reply must never select detached fallback.
pub(crate) async fn live_delivery_status(
    uow: &IngressUnitOfWork,
    stop: Option<&CancellationToken>,
    context: &SmIngressAppendContext,
    target: &FullJid,
) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
    // Keep transaction and canonical decoding state off the deeply nested
    // interpreter future: unoptimized builds must fit the default thread stack.
    bounded(Box::pin(async {
        check_stop(stop)?;
        status_command(uow, context, target).await
    }))
    .await
}

/// The production socket boundary supplies an owned enqueue witness so a room
/// actor can validate the frozen occupancy and invoke it synchronously.
pub(crate) async fn accept_live_delivery_guarded(
    uow: &IngressUnitOfWork,
    stop: Option<&CancellationToken>,
    context: &SmIngressAppendContext,
    target: &FullJid,
    stanza: &Stanza,
    proof: RoomChildProof<'_>,
    enqueue: impl FnOnce() -> BroadcastOutcome + Send + 'static,
) -> FullJidDeliveryOutcome {
    let stopped = stop.cloned();
    let enqueue = move || {
        if stopped
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            BroadcastOutcome::NotConnected
        } else {
            enqueue()
        }
    };
    report_outcome(
        bounded(Box::pin(accept_live_delivery_guarded_inner(
            uow,
            context,
            target,
            stanza,
            proof,
            enqueue,
            Admission {
                admitted: true,
                cancellation: None,
                stop: stop.cloned(),
            },
        )))
        .await,
        context,
        target,
    )
}

async fn accept_live_delivery_guarded_inner(
    uow: &IngressUnitOfWork,
    context: &SmIngressAppendContext,
    target: &FullJid,
    stanza: &Stanza,
    proof: RoomChildProof<'_>,
    enqueue: impl FnOnce() -> BroadcastOutcome + Send + 'static,
    admission: Admission,
) -> Result<FullJidDeliveryOutcome, IngressUowError> {
    admission.check()?;
    let manifest = super::room_manifest_replay::load(uow, context, target, stanza).await?;
    accept_live_delivery_inner(
        uow,
        context,
        target,
        stanza,
        || async {
            match manifest {
                Some(manifest) => {
                    super::room_manifest_replay::enqueue(
                        &manifest,
                        proof.registry,
                        &context.receipt,
                        target,
                        enqueue,
                    )
                    .await
                }
                None => Ok(enqueue()),
            }
        },
        true,
        admission,
    )
    .await
}

fn check_stop(stop: Option<&CancellationToken>) -> Result<(), IngressUowError> {
    if stop.is_some_and(CancellationToken::is_cancelled) {
        Err(IngressUowError::AuthorityStopped)
    } else {
        Ok(())
    }
}

fn report_outcome(
    result: Result<FullJidDeliveryOutcome, IngressUowError>,
    context: &SmIngressAppendContext,
    target: &FullJid,
) -> FullJidDeliveryOutcome {
    match result {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::debug!(%error, message_key = ?context.message_key, %target,
                "live delivery authority unresolved; suppressing retry and fallback");
            FullJidDeliveryOutcome::MaybeCommitted
        }
    }
}

/// What a live delivery re-checks between its transactions: whether the
/// authority admitted it and whether it has since been cancelled or stopped.
/// Owned, so the check can run inside a command on the writer thread.
#[derive(Clone)]
struct Admission {
    admitted: bool,
    cancellation: Option<CancellationToken>,
    stop: Option<CancellationToken>,
}

impl Admission {
    fn check(&self) -> Result<(), IngressUowError> {
        let cancelled = |token: &Option<CancellationToken>| {
            token.as_ref().is_some_and(CancellationToken::is_cancelled)
        };
        if !self.admitted || cancelled(&self.cancellation) || cancelled(&self.stop) {
            Err(IngressUowError::AuthorityStopped)
        } else {
            Ok(())
        }
    }
}

async fn accept_live_delivery_inner<F, Fut>(
    uow: &IngressUnitOfWork,
    context: &SmIngressAppendContext,
    target: &FullJid,
    stanza: &Stanza,
    enqueue: F,
    sealed_sink_guarded: bool,
    admission: Admission,
) -> Result<FullJidDeliveryOutcome, IngressUowError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<BroadcastOutcome, IngressUowError>>,
{
    admission.check()?;
    let owner = NodeIdentity::local();
    // Carbon and room envelopes have dedicated full-payload validators.
    // Run their pooled reads before taking the canonical transaction lock.
    let reference = IngressAppendObligationRef::for_message(Some(context), stanza)
        .ok_or(IngressUowError::EffectIntentConflict)?;
    super::append_authority::check_resource_binding(
        stanza,
        context.receipt.kind.to_storage(),
        target,
    )
    .map_err(|_| IngressUowError::EffectIntentConflict)?;
    if context.receipt.kind.to_storage()
        != waddle_xmpp::ingress::IngressEffectKind::RouteDirect.storage_tag()
        || matches!(stanza, Stanza::Message(message) if message.type_ == xmpp_parsers::message::MessageType::Groupchat)
    {
        super::append_authority::check_canonical_obligation(
            uow.database(),
            stanza,
            &reference,
            uow.occupant_id_secret(),
        )
        .await
        .map_err(|_| IngressUowError::EffectIntentConflict)?;
    }
    let obligation = obligation(context, target);
    let claim = match claim_command(
        uow,
        context,
        target,
        stanza,
        sealed_sink_guarded,
        &owner,
        &admission,
    )
    .await?
    {
        Claimed::Status(status) => return Ok(status),
        Claimed::Claim(claim) => claim,
    };
    let lease = match claim {
        SendClaim::Acquired(lease) => lease,
        SendClaim::Completed => return Ok(FullJidDeliveryOutcome::Delivered),
        SendClaim::Busy | SendClaim::Ambiguous => {
            return Ok(FullJidDeliveryOutcome::MaybeCommitted);
        }
    };
    #[cfg(test)]
    test_hooks::after_claim(context.message_key, target).await;
    admission.check()?;
    match start_command(uow, context, target, &obligation, &lease, &admission).await? {
        Started::Accepted(status) => return Ok(status),
        Started::Refused => return Ok(FullJidDeliveryOutcome::MaybeCommitted),
        Started::Ready => {}
    }
    admission.check()?;
    #[cfg(test)]
    test_hooks::after_start(context.message_key, target).await;
    admission.check()?;
    let outcome = enqueue().await?;
    // No transaction or canonical lock is held while touching the sink.
    // Failed completion leaves Started, excluding retry until its recovery deadline.
    settle_command(uow, &lease, outcome == BroadcastOutcome::Delivered).await?;
    Ok(match outcome {
        BroadcastOutcome::Delivered => FullJidDeliveryOutcome::Delivered,
        BroadcastOutcome::DroppedFull => FullJidDeliveryOutcome::Dropped,
        BroadcastOutcome::NotConnected | BroadcastOutcome::DroppedClosed => {
            FullJidDeliveryOutcome::Unavailable
        }
    })
}

async fn bounded<T>(
    operation: impl Future<Output = Result<T, IngressUowError>>,
) -> Result<T, IngressUowError> {
    tokio::time::timeout(OPERATION_TIMEOUT, operation)
        .await
        .map_err(|_| IngressUowError::Timeout)?
}

fn obligation(context: &SmIngressAppendContext, target: &FullJid) -> SendObligation {
    SendObligation {
        message: context.message_key,
        receipt: context.receipt.clone(),
        recipient: target.clone(),
    }
}

/// What a claim command saw: a status that settles the delivery, or the claim.
#[derive(Debug)]
enum Claimed {
    Status(FullJidDeliveryOutcome),
    Claim(SendClaim),
}

/// What a start command saw.
#[derive(Debug)]
enum Started {
    /// Another path already accepted the resource.
    Accepted(FullJidDeliveryOutcome),
    /// The lease no longer permits invoking the sink.
    Refused,
    Ready,
}

/// The durable status of one resource, authorized against the frozen intent:
/// one write transaction.
#[track_caller]
fn status_command<'a>(
    uow: &'a IngressUnitOfWork,
    context: &SmIngressAppendContext,
    target: &FullJid,
) -> impl Future<Output = Result<Option<FullJidDeliveryOutcome>, IngressUowError>> + 'a {
    let (context, target) = (context.clone(), target.clone());
    uow.write_command(WRITER_ACQUISITION, move |write| {
        let tx = write.transaction_mut();
        authorize_resource(tx, &context, &target)?;
        let status = delivery_status_in_write(tx, &obligation(&context, &target))?;
        Ok(Settle::Commit(status))
    })
}

/// Authorize the resource and the stanza, report an existing acceptance, or
/// otherwise take the durable send claim: one write transaction, committed
/// before the sink is touched.
#[track_caller]
fn claim_command<'a>(
    uow: &'a IngressUnitOfWork,
    context: &SmIngressAppendContext,
    target: &FullJid,
    stanza: &Stanza,
    sealed_sink_guarded: bool,
    owner: &NodeIdentity,
    admission: &Admission,
) -> impl Future<Output = Result<Claimed, IngressUowError>> + 'a {
    let obligation = obligation(context, target);
    let (context, target, stanza) = (context.clone(), target.clone(), stanza.clone());
    let (owner, admission) = (owner.clone(), admission.clone());
    let occupant_id_secret = uow.occupant_id_secret().cloned();
    uow.write_command(WRITER_ACQUISITION, move |write| {
        let tx = write.transaction_mut();
        let intents = authorize_resource(tx, &context, &target)?;
        let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, context.message_key)?
            .ok_or(IngressUowError::EffectIntentMessageMissing)?;
        super::room_manifest_replay::validate_child(&envelope, &context.receipt, &target, &stanza)?;
        if envelope.room_manifest().is_some() && !sealed_sink_guarded {
            return Err(IngressUowError::EffectIntentConflict);
        }
        authorize_direct_stanza(
            tx,
            &context,
            &target,
            &stanza,
            &intents,
            occupant_id_secret.as_ref(),
        )?;
        if let Some(status) = delivery_status_in_write(tx, &obligation)? {
            return Ok(Settle::Commit(Claimed::Status(status)));
        }
        admission.check()?;
        let claim = SendAttemptRepository::claim_in_write(tx, &obligation, &owner, LEASE_DURATION)?;
        Ok(Settle::Commit(Claimed::Claim(claim)))
    })
}

/// Re-authorize the resource, then move the claimed lease to started: one
/// write transaction, committed before the sink is touched. A refused start
/// writes nothing and rolls back.
#[track_caller]
fn start_command<'a>(
    uow: &'a IngressUnitOfWork,
    context: &SmIngressAppendContext,
    target: &FullJid,
    obligation: &SendObligation,
    lease: &SendLease,
    admission: &Admission,
) -> impl Future<Output = Result<Started, IngressUowError>> + 'a {
    let (context, target) = (context.clone(), target.clone());
    let (obligation, lease, admission) = (obligation.clone(), lease.clone(), admission.clone());
    uow.write_command(WRITER_ACQUISITION, move |write| {
        let tx = write.transaction_mut();
        authorize_resource(tx, &context, &target)?;
        if let Some(status) = accepted_status_in_write(tx, &obligation)? {
            return Ok(Settle::Commit(Started::Accepted(status)));
        }
        admission.check()?;
        if !SendAttemptRepository::start_in_write(tx, &lease)? {
            return Ok(Settle::Rollback(Started::Refused));
        }
        Ok(Settle::Commit(Started::Ready))
    })
}

/// Record the sink's observed outcome on the lease: one write transaction.
#[track_caller]
fn settle_command<'a>(
    uow: &'a IngressUnitOfWork,
    lease: &SendLease,
    delivered: bool,
) -> impl Future<Output = Result<(), IngressUowError>> + 'a {
    let lease = lease.clone();
    uow.write_command(WRITER_ACQUISITION, move |write| {
        let tx = write.transaction_mut();
        let changed = if delivered {
            SendAttemptRepository::complete_in_write(tx, &lease)?
        } else {
            SendAttemptRepository::release_proven_not_enqueued_in_write(tx, &lease)?
        };
        if !changed {
            return Err(IngressUowError::InvalidStoredSendAttempt);
        }
        Ok(Settle::Commit(()))
    })
}

fn authorize_resource(
    tx: &mut WriteTransaction<'_, '_>,
    context: &SmIngressAppendContext,
    target: &FullJid,
) -> Result<Vec<IngressEffectIntent>, IngressUowError> {
    // Loading intents takes the canonical lock, protecting subsequent receipt,
    // custody, claim and progress reads against competing writers.
    let intents = EffectIntentRepository::load_in_write(tx, context.message_key)?;
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, context.message_key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    if envelope.room_manifest().is_some_and(|manifest| {
        manifest.message_key() != context.message_key
            || !manifest.contains(&context.receipt, Some(target))
    }) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    let authorized = intents.iter().any(|intent| {
        if super::receipt_key(intent).ok().as_ref() != Some(&context.receipt) {
            return false;
        }
        match intent {
            IngressEffectIntent::RouteDirect {
                recipient, fanout, ..
            } => *recipient == target.to_bare() && fanout.contains(target),
            IngressEffectIntent::RouteMucGroupchat { occupants, .. }
            | IngressEffectIntent::RouteMucSystemBroadcast { occupants, .. } => {
                occupants.contains(target)
            }
            IngressEffectIntent::Carbons {
                excluded_source,
                carbon_recipients,
                ..
            } => excluded_source != target && carbon_recipients.contains(target),
            IngressEffectIntent::RelayCarbons { owner, exclude, .. } => {
                *owner == target.to_bare() && !exclude.contains(target)
            }
            _ => false,
        }
    });
    if !authorized
        || ArchiveDispatchRepository::positions_in_write(tx, context.message_key, &context.receipt)?
            != context.archive_positions
    {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(intents)
}

enum PinVerdict {
    NotPin,
    Matches,
    Mismatch,
}

fn pin_mutation_verdict(
    envelope: &crate::ingress_substrate::MessageEnvelope,
    intents: &[IngressEffectIntent],
    stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
    message: &xmpp_parsers::message::Message,
) -> Result<PinVerdict, IngressUowError> {
    let mut pin_owned = false;
    for intent in intents {
        let IngressEffectIntent::DmPinMutation {
            pair,
            target_stanza_id,
            action,
        } = intent
        else {
            continue;
        };
        pin_owned = true;
        let mutation = DmPinMutation {
            pair: DmPairKey::new(pair.0.clone(), pair.1.clone()),
            target_stanza_id: target_stanza_id.clone(),
            action: action.clone(),
        };
        let expected =
            crate::server::routes::websocket::handlers::message::dm_pin::recorded_pin_message(
                envelope, &mutation, stanza_id,
            )?;
        if expected == *message {
            return Ok(PinVerdict::Matches);
        }
    }
    Ok(if pin_owned {
        PinVerdict::Mismatch
    } else {
        PinVerdict::NotPin
    })
}

fn rebuilt_recipient_copy_matches(
    envelope: &crate::ingress_substrate::MessageEnvelope,
    intents: &[IngressEffectIntent],
    target: &FullJid,
    message: &xmpp_parsers::message::Message,
) -> bool {
    let mut expected = envelope.message().clone();
    let recipient = target.to_bare();
    super::recorded::withhold_sender_archive_stamp(&mut expected, &recipient);
    let mut archived_recipient = false;
    for intent in intents {
        if let IngressEffectIntent::ArchiveAuthoritative {
            archive, stanza_id, ..
        } = intent
        {
            if *archive == recipient {
                archived_recipient = true;
                waddle_xmpp_core::xep0359::add_stanza_id(&mut expected, stanza_id);
            }
        }
    }
    super::append_authority::recipient_copy_matches(
        &expected,
        message,
        &recipient,
        archived_recipient,
    )
}

fn authorize_direct_stanza(
    tx: &mut WriteTransaction<'_, '_>,
    context: &SmIngressAppendContext,
    target: &FullJid,
    stanza: &Stanza,
    intents: &[IngressEffectIntent],
    occupant_id_secret: Option<&waddle_xmpp::xep::xep0421::OccupantIdSecret>,
) -> Result<(), IngressUowError> {
    let Some(intent @ IngressEffectIntent::RouteDirect { route_identity, .. }) = intents
        .iter()
        .find(|intent| super::receipt_key(intent).ok().as_ref() == Some(&context.receipt))
    else {
        return Ok(());
    };
    let envelope = CanonicalMessageRepository::load_envelope_in_write(tx, context.message_key)?
        .ok_or(IngressUowError::EffectIntentMessageMissing)?;
    let Stanza::Message(message) = stanza else {
        return Err(IngressUowError::EffectIntentConflict);
    };
    if matches!(
        intent,
        IngressEffectIntent::RouteDirect {
            prepared: Some(_),
            ..
        }
    ) {
        return if super::recorded::prepared_direct_message(&envelope, intent).is_some_and(
            |expected| super::append_authority::same_message_content(expected, message),
        ) {
            Ok(())
        } else {
            Err(IngressUowError::EffectIntentConflict)
        };
    }
    if let Some(expected) = super::invitation_authority::recorded_message(
        &envelope,
        intents,
        &context.receipt,
        occupant_id_secret,
    )? {
        return if super::append_authority::same_message_content(&expected, message) {
            Ok(())
        } else {
            Err(IngressUowError::EffectIntentConflict)
        };
    }
    if let waddle_xmpp::ingress::EffectMessageIdentity::StanzaId(stanza_id) = route_identity {
        match pin_mutation_verdict(&envelope, intents, stanza_id, message)? {
            PinVerdict::NotPin => {}
            PinVerdict::Matches => return Ok(()),
            PinVerdict::Mismatch => return Err(IngressUowError::EffectIntentConflict),
        }
    }
    if !message.to.as_ref().is_some_and(|to| {
        to.try_as_full()
            .map_or_else(|_| to.to_bare() == target.to_bare(), |full| full == target)
    }) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    if super::recovery_rebuild::rebuildable_direct_route(&envelope, intents, intent) {
        if !rebuilt_recipient_copy_matches(&envelope, intents, target, message) {
            return Err(IngressUowError::EffectIntentConflict);
        }
    } else if matches!(
        route_identity,
        waddle_xmpp::ingress::EffectMessageIdentity::StanzaId(_)
            | waddle_xmpp::ingress::EffectMessageIdentity::OriginId(_)
    ) && !super::receipts::routing::message_identity(message, route_identity)
    {
        return Err(IngressUowError::EffectIntentConflict);
    }
    // Generated CaptureOrdinal/InboxPush effects have no recorded payload or
    // wire identity. Their typed planner association supplies stanza authority;
    // the exact immutable receipt and resource still authorize the lease.
    Ok(())
}

async fn accepted_status(
    tx: &mut IngressUowTransaction<'_>,
    obligation: &SendObligation,
) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
    if SendAttemptRepository::has_custody(tx, obligation).await? {
        return Ok(Some(FullJidDeliveryOutcome::QueuedDetached));
    }
    if EffectReceiptRepository::contains(
        tx,
        obligation.message,
        obligation.receipt.kind,
        &obligation.receipt.semantic_identity_hash,
    )
    .await?
        || DeliveryProgressRepository::load(tx, obligation.message, &obligation.receipt)
            .await?
            .contains(&obligation.recipient)
        || SendAttemptRepository::has_resource_receipt(tx, obligation).await?
    {
        return Ok(Some(FullJidDeliveryOutcome::Delivered));
    }
    Ok(None)
}

fn accepted_status_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    obligation: &SendObligation,
) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
    if SendAttemptRepository::has_custody_in_write(tx, obligation)? {
        return Ok(Some(FullJidDeliveryOutcome::QueuedDetached));
    }
    if EffectReceiptRepository::contains_in_write(
        tx,
        obligation.message,
        obligation.receipt.kind,
        &obligation.receipt.semantic_identity_hash,
    )? || DeliveryProgressRepository::load_in_write(tx, obligation.message, &obligation.receipt)?
        .contains(&obligation.recipient)
        || SendAttemptRepository::has_resource_receipt_in_write(tx, obligation)?
    {
        return Ok(Some(FullJidDeliveryOutcome::Delivered));
    }
    Ok(None)
}

pub(super) async fn delivery_status(
    tx: &mut IngressUowTransaction<'_>,
    obligation: &SendObligation,
) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
    if let Some(status) = accepted_status(tx, obligation).await? {
        return Ok(Some(status));
    }
    Ok(attempt_status(
        SendAttemptRepository::status(tx, obligation).await?,
    ))
}

fn delivery_status_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    obligation: &SendObligation,
) -> Result<Option<FullJidDeliveryOutcome>, IngressUowError> {
    if let Some(status) = accepted_status_in_write(tx, obligation)? {
        return Ok(Some(status));
    }
    Ok(attempt_status(SendAttemptRepository::status_in_write(
        tx, obligation,
    )?))
}

/// What a recorded send attempt proves about the resource, if anything.
fn attempt_status(status: Option<SendAttemptStatus>) -> Option<FullJidDeliveryOutcome> {
    match status {
        Some(SendAttemptStatus::Completed) => Some(FullJidDeliveryOutcome::Delivered),
        Some(SendAttemptStatus::Leased | SendAttemptStatus::Started) => {
            Some(FullJidDeliveryOutcome::MaybeCommitted)
        }
        None | Some(SendAttemptStatus::ExpiredStarted | SendAttemptStatus::ExpiredLease) => None,
    }
}

#[cfg(test)]
#[path = "live_delivery_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "live_delivery_command_tests.rs"]
mod command_tests;

#[cfg(test)]
#[path = "live_delivery_test_hooks.rs"]
pub(crate) mod test_hooks;
