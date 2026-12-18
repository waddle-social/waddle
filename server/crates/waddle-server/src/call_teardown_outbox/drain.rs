//! Execution of claimed teardown intents against the node-local SFU and
//! XMPP room actor graph.

use crate::server::routes::call_thread_end::CallThreadCompletionFence;
use std::collections::HashSet;
use std::sync::Arc;

use jid::BareJid;
use kameo::actor::ActorRef;
use waddle_sfu::{
    CallId, CallRoomOwner, CallTeardownIntentLite, Identity, LiveKitTeardownExecutor,
    ObservedCallSids, ParticipantRemovalCause, SfuService, TeardownExecution, TeardownTargetLite,
};
use waddle_xmpp::muc::room_actor::GetActiveMujiSessions;
use waddle_xmpp::muc::room_registry_actor::{
    GetTerminalMujiRoomAuthority, LocalRoomJids, RoomRegistryActor, TerminalMujiRoomAuthority,
};

use super::CallTeardownOutboxError;
use super::CallTeardownOutboxStore;
use super::{
    CallTeardownIntent, CallTeardownJob, CallTeardownLastError, CallTeardownRetryOutcome,
    CallTeardownRetryReason, TeardownTarget,
};
use crate::server::routes::muc_muji_clear::{DepartureEvidence, WebhookEffectOutcome};
use crate::server::routes::websocket::{get_room_actor_result, WebSocketState};

const ROOM_OWNERSHIP_LOOKUP_TIMEOUT: std::time::Duration =
    waddle_xmpp::muc::ROOM_REGISTRY_REPLY_TIMEOUT;
const OWNERSHIP_DEAD_LETTER_MS: i64 = 24 * 60 * 60 * 1_000;
const CLOCK_SKEW_MARGIN_MS: i64 = 2_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CallTeardownDrainSummary {
    pub drained: u64,
    pub requeued: u64,
    pub failed: u64,
}

/// Drain a bounded batch. Ordinary Muji effects require the room owner and
/// raw 1:1 effects require their producing process. Authorized retirement
/// receipts travel across owners and execute under exact provider fences.
#[cfg(test)]
pub(crate) async fn drain_due(
    state: &WebSocketState,
    batch_size: usize,
) -> Result<CallTeardownDrainSummary, CallTeardownOutboxError> {
    drain_due_from(state, &state.deps.protocol.call_teardown_outbox, batch_size).await
}

/// Drain one tenant's teardown outbox `store`; the sweep walks each served
/// tenant's store (ADR-0022).
pub(crate) async fn drain_due_from(
    state: &WebSocketState,
    store: &CallTeardownOutboxStore,
    batch_size: usize,
) -> Result<CallTeardownDrainSummary, CallTeardownOutboxError> {
    drain_store_at(state, store, batch_size, crate::time::now_ms()).await
}

/// Fresh MUC admission may finish an owed terminal sweep on the exact room
/// owner without waiting for another replica's fixed deferral interval.
/// No provider I/O is involved. A dormant clustered room has no owner to
/// clear advertisements, but cannot admit a call until its actor is loaded.
pub(crate) async fn drain_terminal_muji_for_call(
    state: &WebSocketState,
    call_id: &CallId,
) -> Result<(), CallTeardownOutboxError> {
    let (Some(manager), Some(CallRoomOwner::MucRoom(room_jid))) = (
        state.deps.app_state.call_binding_manager(),
        CallRoomOwner::parse(call_id.as_str()),
    ) else {
        return Ok(());
    };
    if !matches!(
        state
            .room_registry_of(&room_jid)
            .ask(GetTerminalMujiRoomAuthority {
                room_jid: room_jid.clone()
            })
            .reply_timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT)
            .await,
        Ok(TerminalMujiRoomAuthority::Local(_))
    ) {
        return Ok(());
    }
    let Some(store) = manager.binding_outbox(call_id) else {
        return Ok(());
    };
    let Some(mut claim) = claim_terminal_sweep(Arc::clone(&store), call_id.clone()).await? else {
        return Ok(());
    };
    let job = &claim.job;
    let execution = tokio::time::timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT, async {
        match classify_binding(state, &job.intent).await {
            BoundIntentDisposition::TerminalRoomSweep => {
                execute_intent(state, &store, None, job, true).await
            }
            BoundIntentDisposition::Stale => IntentExecution::Stale,
            _ => IntentExecution::Unattempted,
        }
    })
    .await;
    match execution {
        Ok(IntentExecution::Done | IntentExecution::Stale) => {
            store.mark_done(job).await?;
        }
        _ => {
            store.release_claim(job).await?;
        }
    }
    claim.armed = false;
    Ok(())
}

/// The acquisition itself can commit just before a caller is cancelled.
/// Keep it in an independently running task whose returned guard releases
/// the exact claim on drop, including if nobody receives its result.
async fn claim_terminal_sweep(
    store: Arc<CallTeardownOutboxStore>,
    call_id: CallId,
) -> Result<Option<TerminalSweepClaim>, CallTeardownOutboxError> {
    tokio::spawn(async move {
        let job = store
            .claim_terminal_muji_for_call(&call_id, crate::time::now_ms())
            .await?;
        Ok(job.map(|job| TerminalSweepClaim {
            store,
            job,
            armed: true,
        }))
    })
    .await
    .map_err(CallTeardownOutboxError::TerminalClaimWorkerStopped)?
}

struct TerminalSweepClaim {
    store: Arc<CallTeardownOutboxStore>,
    job: CallTeardownJob,
    armed: bool,
}

impl Drop for TerminalSweepClaim {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let store = Arc::clone(&self.store);
        let job = self.job.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = store.release_claim(&job).await {
                    tracing::warn!(%error, intent_id = %job.intent_id.as_str(), "could not release cancelled terminal Muji claim; stale claim recovery will retry");
                }
            });
        }
    }
}

#[cfg(test)]
pub(super) async fn drain_due_at(
    state: &WebSocketState,
    batch_size: usize,
    now_ms: i64,
) -> Result<CallTeardownDrainSummary, CallTeardownOutboxError> {
    drain_store_at(
        state,
        &state.deps.protocol.call_teardown_outbox,
        batch_size,
        now_ms,
    )
    .await
}

pub(crate) async fn drain_store_at(
    state: &WebSocketState,
    store: &CallTeardownOutboxStore,
    batch_size: usize,
    now_ms: i64,
) -> Result<CallTeardownDrainSummary, CallTeardownOutboxError> {
    let jobs = store.claim_due_at(batch_size, now_ms).await?;
    let needs_room_ownership = jobs.iter().any(|job| {
        !matches!(
            job.intent.target,
            TeardownTarget::DisplacedParticipant { .. }
                | TeardownTarget::MucAuthorizationRecheck { .. }
        ) && !is_bound_terminal_sweep(&job.intent)
            && job.intent.room_scope().is_some()
    });
    let local_rooms = if needs_room_ownership {
        local_room_jids(&state.deps.protocol.room_registry).await
    } else {
        Ok(HashSet::new())
    };
    let mut summary = CallTeardownDrainSummary::default();

    for mut job in jobs {
        // A recheck is a current-authorization obligation, not a historical
        // eviction. If its producer could not read the incumbent, pin it to
        // the first exact durable binding read, before any provider I/O.
        if matches!(
            job.intent.target,
            TeardownTarget::MucAuthorizationRecheck { .. }
        ) && job.intent.binding_id.is_none()
        {
            let Some(manager) = state.deps.app_state.call_binding_manager() else {
                store.mark_done(&job).await?;
                continue;
            };
            match manager.read_active_binding(&job.intent.call_id).await {
                Ok(Some(binding)) => {
                    if !store.pin_recheck_binding(&job, binding.id).await? {
                        continue;
                    }
                    job.intent.binding_id = Some(binding.id);
                }
                Ok(None)
                | Err(crate::call_binding_runtime::CallBindingManagerError::UnknownOwner) => {
                    if store.mark_done(&job).await? {
                        summary.drained += 1;
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!(call_id = %job.intent.call_id, %error,
                        "could not pin authorization recheck to durable binding");
                    store.release_claim_at(&job, now_ms).await?;
                    continue;
                }
            }
        }
        let observed_revocation = matches!(
            job.intent.target,
            TeardownTarget::RemovedParticipant {
                cause: ParticipantRemovalCause::ObservedRevokedCredential,
                ..
            }
        );
        let portable = matches!(
            job.intent.target,
            TeardownTarget::DisplacedParticipant { .. }
        );
        let room_scope = if portable {
            None
        } else {
            job.intent.room_scope()
        };
        let _producing_node_guard = if !portable && room_scope.is_none() {
            let guard = match job.producing_node.as_ref() {
                Some(producer) => store.guard_if_current_producer(producer).await,
                None => None,
            };
            // A sid fence travels with the intent, not with the process:
            // the executor refuses fenced work until an authoritative
            // reconcile pass and resolves missing-registry fences against
            // LiveKit live state, so a fenced row is safe to execute on a
            // replacement process. Requiring the exact producer epoch
            // would strand cleanup forever after a crash between persist
            // and admin success (#1612 review round 9). Only UNFENCED
            // rows still need their producer's process-local registry.
            let sid_fenced = job.intent.room_sid.is_some()
                || matches!(
                    &job.intent.target,
                    TeardownTarget::Participant {
                        participant_sid: Some(_),
                        ..
                    } | TeardownTarget::RemovedParticipant {
                        participant_sid: Some(_),
                        ..
                    }
                );
            match guard {
                Some(guard) => Some(guard),
                None if sid_fenced => {
                    tracing::info!(
                        call_id = %job.intent.call_id,
                        intent_id = %job.intent_id.as_str(),
                        "call teardown 1:1 producer is gone; executing under sid fences"
                    );
                    None
                }
                None => {
                    // An uncertain provider request is fenced for its own
                    // settlement interval, not the 24-hour custody retention
                    // of the outbox row. Settle the exact abandoned operation
                    // as soon as its quarantine allows, even if the row must
                    // remain queued for a producer on another replica.
                    let old_enough =
                        now_ms.saturating_sub(job.created_at_ms) >= OWNERSHIP_DEAD_LETTER_MS;
                    if old_enough {
                        tracing::warn!(
                            call_id = %job.intent.call_id,
                            intent_id = %job.intent_id.as_str(),
                            age_ms = now_ms.saturating_sub(job.created_at_ms),
                            "call teardown 1:1 intent never reached its producing node; dead-lettering"
                        );
                        if store
                            .fail_claim_at(
                                &job,
                                CallTeardownLastError::ProducerNeverDrained,
                                now_ms,
                            )
                            .await?
                        {
                            summary.failed += 1;
                        }
                    } else {
                        store.release_abandoned_claim_at(&job, now_ms).await?;
                    }
                    continue;
                }
            }
        } else {
            None
        };

        // A terminal sweep consults its tenant's exact registry and claim
        // authority below. The generic local-room list cannot distinguish
        // a remote owner from an unloaded durable room.
        if let Some(room_jid) = room_scope.filter(|_| {
            !is_bound_terminal_sweep(&job.intent)
                && !matches!(
                    job.intent.target,
                    TeardownTarget::MucAuthorizationRecheck { .. }
                )
        }) {
            let owned = match &local_rooms {
                Ok(rooms) => rooms.contains(&room_jid),
                Err(()) => {
                    // A registry timeout or stopped mailbox says nothing
                    // about ownership. Preserve the row for a later healthy
                    // lookup instead of converting a transient control-plane
                    // failure into a permanent dead letter.
                    store.release_claim_at(&job, now_ms).await?;
                    continue;
                }
            };
            if !owned {
                // Some targets need no room actor and may execute here
                // when NOBODY owns the room; when another node owns it,
                // keep releasing so the owner runs it with its live
                // actor. Without this, after a restart a dynamic room
                // nobody rejoined never re-enters LocalRoomJids and the
                // ownership gate would starve the row until dead-letter
                // (#1612 review rounds 12 and 14).
                if executes_without_room_owner(&job.intent) {
                    // fall through to execution below
                } else {
                    let old_enough =
                        now_ms.saturating_sub(job.created_at_ms) >= OWNERSHIP_DEAD_LETTER_MS;
                    if old_enough {
                        tracing::warn!(
                            call_id = %job.intent.call_id,
                            intent_id = %job.intent_id.as_str(),
                            room = %room_jid,
                            age_ms = now_ms.saturating_sub(job.created_at_ms),
                            "call teardown room-scoped intent never reached an owning node; dead-lettering"
                        );
                        if store
                            .fail_claim_at(&job, CallTeardownLastError::RoomNeverOwned, now_ms)
                            .await?
                        {
                            summary.failed += 1;
                        }
                        continue;
                    }
                    // Ownership misses are not attempts. Abandon this
                    // exact claim and settle only elapsed provider custody
                    // within the same queue transaction.
                    store.release_abandoned_claim_at(&job, now_ms).await?;
                    continue;
                }
            }
        }

        // A delayed intent must name the durable incarnation that produced it.
        // An ended binding can owe a room actor advertisement sweep, but may
        // never execute another provider operation or touch a successor.
        let terminal_room_sweep = match classify_binding(state, &job.intent).await {
            BoundIntentDisposition::Active => false,
            BoundIntentDisposition::TerminalRoomSweep => true,
            BoundIntentDisposition::Stale => {
                if store.mark_done(&job).await? {
                    summary.drained += 1;
                    waddle_xmpp::telemetry::call::increment_call_teardown_stale_dropped();
                }
                continue;
            }
            BoundIntentDisposition::Retryable => {
                if is_bound_terminal_sweep(&job.intent) {
                    // This terminal obligation gates fresh call admission;
                    // lookup/ownership uncertainty must not dead-letter it.
                    store.release_claim_at(&job, now_ms).await?;
                    continue;
                }
                match store
                    .retry_or_fail(&job, CallTeardownRetryReason::LiveKitExecutorUnavailable)
                    .await?
                {
                    CallTeardownRetryOutcome::Requeued { .. } => summary.requeued += 1,
                    CallTeardownRetryOutcome::Failed { .. } => summary.failed += 1,
                    CallTeardownRetryOutcome::ClaimLost => {}
                }
                continue;
            }
        };

        if let TeardownTarget::Participant { identity, .. }
        | TeardownTarget::RemovedParticipant { identity, .. } = &job.intent.target
        {
            // Credential removal touches only the observed SFU participant.
            // Missing room-actor cleanup cannot defer it.
            if !observed_revocation
                && job.intent.room_scope().is_some()
                && store
                    .has_pending_muji_presence_clear(
                        &job.intent.call_id,
                        job.intent.binding_id,
                        identity,
                    )
                    .await?
            {
                store.release_claim_at(&job, now_ms).await?;
                continue;
            }
        }

        // Registry restoration and new mints can refresh the local
        // timestamp while the revoked SID is still the live media holder.
        // The bound executor compares the actual participant SID.
        if !observed_revocation
            && stale_superseded_by_live_participant(
                state.deps.protocol.sfu.as_deref(),
                &job.intent,
                job.created_at_ms,
            )
        {
            tracing::info!(
                call_id = %job.intent.call_id,
                intent_id = %job.intent_id.as_str(),
                "call teardown intent was superseded by a rejoin registered after the \
                 intent was created; skipping stale drain item"
            );
            if store.mark_done(&job).await? {
                summary.drained += 1;
                waddle_xmpp::telemetry::call::increment_call_teardown_stale_dropped();
            }
            continue;
        }

        // The executor of the SFU this call lives on (the tenant's own when
        // it runs a dedicated SFU), the one the call was minted on.
        let executor = if let Some(manager) = state.deps.app_state.call_binding_manager() {
            job.intent.binding_id.and_then(|binding_id| {
                manager
                    .router()
                    .teardown_executors()
                    .for_binding(&job.intent.call_id, binding_id)
            })
        } else {
            state
                .deps
                .protocol
                .call_teardown_executor
                .as_ref()
                .and_then(|executors| match job.intent.binding_id {
                    Some(binding_id) => executors.for_binding(&job.intent.call_id, binding_id),
                    None => executors.for_call(&job.intent.call_id),
                })
        };
        match execute_intent(state, store, executor.as_ref(), &job, terminal_room_sweep).await {
            IntentExecution::Done => {
                if store.mark_done(&job).await? {
                    summary.drained += 1;
                }
            }
            IntentExecution::Stale => {
                if store.mark_done(&job).await? {
                    summary.drained += 1;
                    waddle_xmpp::telemetry::call::increment_call_teardown_stale_dropped();
                }
            }
            IntentExecution::Unattempted => {
                store.release_claim_at(&job, now_ms).await?;
            }
            IntentExecution::Retryable(reason) => match store.retry_or_fail(&job, reason).await? {
                CallTeardownRetryOutcome::Requeued { .. } => summary.requeued += 1,
                CallTeardownRetryOutcome::Failed { .. } => summary.failed += 1,
                CallTeardownRetryOutcome::ClaimLost => {}
            },
            IntentExecution::Permanent(error) => {
                if store.fail_claim_at(&job, error, now_ms).await? {
                    summary.failed += 1;
                }
            }
        }
    }
    Ok(summary)
}

enum BoundIntentDisposition {
    Active,
    TerminalRoomSweep,
    Stale,
    Retryable,
}

async fn classify_binding(
    state: &WebSocketState,
    intent: &CallTeardownIntent,
) -> BoundIntentDisposition {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return BoundIntentDisposition::Active;
    };
    if matches!(intent.target, TeardownTarget::CallThreadEndRetry { .. }) {
        // The independent persisted thread fence needs no media operation.
        return BoundIntentDisposition::Active;
    }
    let Some(binding_id) = intent.binding_id else {
        return BoundIntentDisposition::Stale;
    };
    let persisted = match manager.binding(&intent.call_id, binding_id).await {
        Ok(Some(binding)) => binding,
        Ok(None) | Err(crate::call_binding_runtime::CallBindingManagerError::UnknownOwner) => {
            return BoundIntentDisposition::Stale;
        }
        Err(error) => {
            tracing::warn!(call_id = %intent.call_id, %error, "could not read exact durable teardown binding");
            return BoundIntentDisposition::Retryable;
        }
    };
    if persisted.end.is_some() {
        let terminal_sweep = matches!(&intent.target, TeardownTarget::MujiRoomSweep {
            expected_admission_ms: Some(expected), ..
        } if *expected == persisted.last_admitted_at_ms)
            && intent.room_sid == persisted.observed_room_sid;
        if !terminal_sweep {
            return BoundIntentDisposition::Stale;
        }
        return match manager.resolve_existing(&intent.call_id).await {
            Ok(None) => BoundIntentDisposition::TerminalRoomSweep,
            Ok(Some(_)) => BoundIntentDisposition::Stale,
            Err(_) => BoundIntentDisposition::Retryable,
        };
    }
    if matches!(intent.target, TeardownTarget::MujiRoomSweep { .. }) {
        // Bound sweeps are appended in the provider-confirmed terminal
        // transaction. A row for an active binding cannot prove an end.
        return BoundIntentDisposition::Stale;
    }
    match manager.resolve_existing(&intent.call_id).await {
        Ok(Some(binding)) if binding.id == binding_id => BoundIntentDisposition::Active,
        Ok(_) => BoundIntentDisposition::Stale,
        Err(error) => {
            tracing::warn!(call_id = %intent.call_id, %error, "could not resolve durable teardown binding; retaining intent");
            BoundIntentDisposition::Retryable
        }
    }
}

/// Late session re-check shared by the destructive execution arms
/// (#1608): `true` when the intent carries session evidence and the
/// participant's live registration is bound to a DIFFERENT session —
/// i.e. a rebind superseded this intent after the drain-loop fence
/// read the binding. Unbound or absent registrations prove nothing
/// and return `false`.
fn session_superseded_by_rebind(
    state: &WebSocketState,
    intent: &CallTeardownIntent,
    participant: &jid::FullJid,
) -> bool {
    let Some(sfu) = state.deps.protocol.sfu.as_ref() else {
        return false;
    };
    session_binding_mismatch(sfu.as_ref(), intent, participant)
}

/// `true` when the intent carries session evidence and `participant`'s
/// live registration is bound to a DIFFERENT session. Unbound or
/// absent registrations prove nothing and return `false`.
fn session_binding_mismatch(
    sfu: &dyn SfuService,
    intent: &CallTeardownIntent,
    participant: &jid::FullJid,
) -> bool {
    let Some(intent_session) = &intent.session else {
        return false;
    };
    let identity = Identity::from_jid(participant.clone());
    sfu.participant_session_binding(&intent.call_id, &identity)
        .is_some_and(|bound| &bound != intent_session)
}

/// A live registration alone does NOT prove a rejoin: on the room-claim
/// owner the registration legitimately survives exactly because the
/// departure this intent represents was never applied there (that is
/// why the intent exists). Only a registration or later locally minted
/// token that POSTDATES the intent's creation PLUS a small cross-node
/// clock-skew margin proves the participant is current; anything else
/// (equal, earlier, within the skew budget, or an implementation that
/// does not track times) must let the intent execute. NTP should keep
/// nodes comfortably inside this 2s budget, and the bias is
/// intentionally toward EXECUTING the intent: the guarded effects are
/// idempotent/no-op bounded, while silently swallowing a real teardown
/// strands state (#1449 review N1/NN1/H3).
fn stale_superseded_by_live_participant(
    sfu: Option<&dyn SfuService>,
    intent: &CallTeardownIntent,
    intent_created_at_ms: i64,
) -> bool {
    let Some(sfu) = sfu else {
        return false;
    };
    let participant = match &intent.target {
        TeardownTarget::Participant { identity, .. }
        | TeardownTarget::RemovedParticipant { identity, .. } => identity,
        TeardownTarget::MujiPresenceClear { departed, .. } => departed,
        // Completion-only and room-wide targets carry no participant to
        // supersede (CallThreadEndRetry is additionally non-destructive).
        TeardownTarget::Room
        | TeardownTarget::MujiPresenceClearOnly { .. }
        | TeardownTarget::DisplacedParticipant { .. }
        | TeardownTarget::MucAuthorizationRecheck { .. }
        | TeardownTarget::MujiRoomSweep { .. }
        | TeardownTarget::CallThreadEndRetry { .. } => return false,
    };
    // #1608 (PR #1626 review): when the intent records the signaling
    // session whose terminate produced it, a live registration bound
    // to a DIFFERENT session proves supersession directly — no clock
    // comparison, no skew budget. This closes the relay-fallback
    // window where the intent is created AFTER the replacement
    // registration and the timestamp fence alone would execute it.
    // An unbound live registration proves nothing either way and
    // falls through to the timestamp fence.
    if session_binding_mismatch(sfu, intent, participant) {
        return true;
    }
    let identity = Identity::from_jid(participant.clone());
    // A restored unbound participant may be a replacement, including one
    // whose token was minted elsewhere. Occupant/TearDown evidence alone
    // cannot identify it. Only a participant-SID-fenced removal can defer the
    // restoration timestamp decision to the executor, which must match that
    // SID before removing the participant. Keep the later-token-mint fence.
    let restored_sid_fenced_departure = matches!(
        &intent.target,
        TeardownTarget::Participant {
            participant_sid: Some(_),
            ..
        } | TeardownTarget::RemovedParticipant {
            participant_sid: Some(_),
            ..
        }
    ) && intent.occupant.is_some()
        && intent.unbound_occupant == waddle_sfu::UnboundOccupantPolicy::TearDown
        && sfu.has_call_participant(&intent.call_id, &identity)
        && sfu
            .participant_occupant_session(&intent.call_id, &identity)
            .is_none()
        && sfu
            .participant_session_binding(&intent.call_id, &identity)
            .is_none();
    [
        if restored_sid_fenced_departure {
            None
        } else {
            sfu.participant_registered_at(&intent.call_id, &identity)
        },
        sfu.participant_last_minted_at(&intent.call_id, &identity),
    ]
    .into_iter()
    .flatten()
    .max()
    .is_some_and(|current_at| {
        current_at.timestamp_millis() > intent_created_at_ms.saturating_add(CLOCK_SKEW_MARGIN_MS)
    })
}

/// Targets allowed to execute on a node that does not own the room
/// actor, provided the room has no claim at all. A completion-only
/// retry needs no actor for its durable effect (the inbox summary).
/// Participant teardown needs a captured participant SID on this path.
/// Occupant/session bindings are node-local evidence: an unlocked claim-absence
/// lookup cannot prevent another owner admitting the same LiveKit identity.
/// Room teardown retains its room-SID fence resolved against LiveKit state.
/// Ordinary Muji presence effects require the owning room actor and stay
/// gated. A durable terminal sweep can also establish single-node absence
/// from the authoritative room registry without accessing the SFU.
fn executes_without_room_owner(intent: &CallTeardownIntent) -> bool {
    match &intent.target {
        TeardownTarget::CallThreadEndRetry { .. } => true,
        TeardownTarget::DisplacedParticipant { .. } => true,
        TeardownTarget::Participant {
            participant_sid, ..
        }
        | TeardownTarget::RemovedParticipant {
            participant_sid, ..
        } => participant_sid.is_some(),
        TeardownTarget::Room => intent.room_sid.is_some(),
        TeardownTarget::MujiRoomSweep { .. } => is_bound_terminal_sweep(intent),
        TeardownTarget::MujiPresenceClear { .. } | TeardownTarget::MujiPresenceClearOnly { .. } => {
            false
        }
        TeardownTarget::MucAuthorizationRecheck { .. } => false,
    }
}

fn is_bound_terminal_sweep(intent: &CallTeardownIntent) -> bool {
    intent.binding_id.is_some()
        && matches!(
            intent.target,
            TeardownTarget::MujiRoomSweep {
                expected_admission_ms: Some(_),
                ..
            }
        )
}

async fn local_room_jids(
    room_registry: &ActorRef<RoomRegistryActor>,
) -> Result<HashSet<BareJid>, ()> {
    room_registry
        .ask(LocalRoomJids)
        .reply_timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT)
        .await
        .map(|rooms| rooms.into_iter().collect())
        .map_err(|error| {
            tracing::warn!(
                error = ?error,
                "call teardown outbox could not resolve locally owned rooms; scoped intents remain queued"
            );
        })
}

enum IntentExecution {
    Done,
    Stale,
    /// Room ownership/adoption is unresolved. Release the claim without
    /// charging an attempt or imposing failure backoff on the real owner.
    Unattempted,
    Retryable(CallTeardownRetryReason),
    /// An unrecoverable invariant violation: dead-letter the row as
    /// `failed` so it stays observable (and prunable) instead of
    /// masquerading as a completed effect.
    Permanent(CallTeardownLastError),
}

async fn execute_intent(
    state: &WebSocketState,
    store: &CallTeardownOutboxStore,
    executor: Option<&LiveKitTeardownExecutor>,
    job: &CallTeardownJob,
    terminal_room_sweep: bool,
) -> IntentExecution {
    let intent = &job.intent;
    if let TeardownTarget::MucAuthorizationRecheck {
        room_jid,
        identity,
        cause,
    } = &intent.target
    {
        return execute_muc_authorization_recheck(state, job, room_jid, identity, *cause).await;
    }
    if terminal_room_sweep {
        let (TeardownTarget::MujiRoomSweep { room_jid, .. }, Some(binding_id)) =
            (&intent.target, intent.binding_id)
        else {
            return IntentExecution::Stale;
        };
        return match crate::server::routes::muc_muji_clear::clear_terminal_muji_room(
            state, room_jid, binding_id, store, job,
        )
        .await
        {
            WebhookEffectOutcome::Completed | WebhookEffectOutcome::Permanent(_) => {
                IntentExecution::Done
            }
            WebhookEffectOutcome::Stale => IntentExecution::Stale,
            WebhookEffectOutcome::Retryable(_) => IntentExecution::Unattempted,
        };
    }
    if let TeardownTarget::MujiPresenceClearOnly { room_jid, departed } = &intent.target {
        return match tokio::time::timeout(
            ROOM_OWNERSHIP_LOOKUP_TIMEOUT,
            crate::server::routes::muc_muji_clear::clear_muji_presence_only_bound(
                state,
                room_jid,
                departed,
                intent.binding_id,
                intent.occupant,
            ),
        )
        .await
        {
            Ok(WebhookEffectOutcome::Completed | WebhookEffectOutcome::Permanent(_)) => {
                IntentExecution::Done
            }
            Ok(WebhookEffectOutcome::Stale) => IntentExecution::Stale,
            Ok(WebhookEffectOutcome::Retryable(_)) | Err(_) => {
                IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClearOnly)
            }
        };
    }
    if let TeardownTarget::MujiPresenceClear {
        room_jid,
        departed,
        participant_sid,
    } = &intent.target
    {
        // #1608: re-check the session binding as late as possible — a
        // rebind can land between the drain-loop fence and this
        // execution, and the destructive presence clear must not
        // remove a NEWER session's advertisement.
        if session_superseded_by_rebind(state, intent, departed) {
            return IntentExecution::Stale;
        }
        let mut observed_sids =
            ObservedCallSids::new(intent.room_sid.clone(), participant_sid.clone());
        observed_sids.binding_id = intent.binding_id;
        let observed_sids = (observed_sids.room_sid.is_some()
            || observed_sids.participant_sid.is_some())
        .then_some(observed_sids);
        return match tokio::time::timeout(
            ROOM_OWNERSHIP_LOOKUP_TIMEOUT,
            crate::server::routes::muc_muji_clear::clear_muji_presence_for_departure_bound(
                state,
                room_jid,
                departed,
                DepartureEvidence {
                    observed_sids: observed_sids.as_ref(),
                    occupant: intent.occupant,
                    unbound: intent.unbound_occupant,
                    session: intent.session.as_ref(),
                    binding_id: intent.binding_id,
                },
            ),
        )
        .await
        {
            Err(_) => IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear),
            Ok(outcome) => match outcome {
                WebhookEffectOutcome::Completed | WebhookEffectOutcome::Permanent(_) => {
                    IntentExecution::Done
                }
                WebhookEffectOutcome::Stale => IntentExecution::Stale,
                WebhookEffectOutcome::Retryable(_) => {
                    IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear)
                }
            },
        };
    }

    if let TeardownTarget::CallThreadEndRetry {
        room_jid,
        thread_id,
        anchor_origin_id,
        started,
        ended,
    } = &intent.target
    {
        // Completion-only: never replays the destructive presence clear.
        // The fence carries the failed thread's persisted payload, so a
        // lost (restart) or replaced (newer call) in-memory entry is
        // completed from the row itself rather than acknowledged away.
        return match tokio::time::timeout(
            ROOM_OWNERSHIP_LOOKUP_TIMEOUT,
            crate::server::routes::call_thread_end::maybe_broadcast_call_thread_ended_for(
                state,
                room_jid,
                Some(CallThreadCompletionFence {
                    thread_id,
                    anchor_origin_id,
                    started: *started,
                    ended: *ended,
                }),
            ),
        )
        .await
        {
            Err(_) => IntentExecution::Retryable(CallTeardownRetryReason::CallThreadEnd),
            Ok(outcome) => match outcome {
                WebhookEffectOutcome::Completed | WebhookEffectOutcome::Permanent(_) => {
                    IntentExecution::Done
                }
                WebhookEffectOutcome::Stale => IntentExecution::Stale,
                WebhookEffectOutcome::Retryable(_) => {
                    IntentExecution::Retryable(CallTeardownRetryReason::CallThreadEnd)
                }
            },
        };
    }

    if let TeardownTarget::MujiRoomSweep { room_jid, .. } = &intent.target {
        let Some(sfu) = state.deps.protocol.sfu.as_ref() else {
            return IntentExecution::Retryable(CallTeardownRetryReason::LiveKitExecutorUnavailable);
        };
        let Some(room_sid) = intent.room_sid.clone() else {
            tracing::warn!(
                call_id = %intent.call_id,
                room = %room_jid,
                "muji room sweep intent is missing the webhook room SID; dead-lettering"
            );
            return IntentExecution::Permanent(CallTeardownLastError::MissingRoomSid);
        };
        let mut observed_sids = ObservedCallSids::new(Some(room_sid.clone()), None);
        observed_sids.binding_id = intent.binding_id;
        let mut departed: HashSet<_> = sfu
            .participants_for_call(&intent.call_id)
            .into_iter()
            .map(|identity| identity.as_jid().clone())
            .collect();
        match get_room_actor_result(state, room_jid).await {
            Ok(Some(actor)) => match actor
                .ask(GetActiveMujiSessions)
                .reply_timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT)
                .await
            {
                Ok(actor_sessions) => departed.extend(actor_sessions),
                Err(error) => {
                    tracing::warn!(
                        room = %room_jid,
                        error = ?error,
                        "muji room sweep could not enumerate actor-held advertisements"
                    );
                    return IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear);
                }
            },
            Ok(None) => {
                tracing::warn!(
                    room = %room_jid,
                    "muji room sweep lost its locally owned room actor before enumeration"
                );
                return IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear);
            }
            Err(error) => {
                tracing::warn!(
                    room = %room_jid,
                    %error,
                    "muji room sweep could not resolve the room actor"
                );
                return IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear);
            }
        }
        for departed_jid in departed {
            let outcome = match tokio::time::timeout(
                ROOM_OWNERSHIP_LOOKUP_TIMEOUT,
                crate::server::routes::muc_muji_clear::clear_muji_presence_for_departure_bound(
                    state,
                    room_jid,
                    &departed_jid,
                    DepartureEvidence {
                        observed_sids: Some(&observed_sids),
                        occupant: None,
                        unbound: waddle_sfu::UnboundOccupantPolicy::Keep,
                        session: None,
                        binding_id: intent.binding_id,
                    },
                ),
            )
            .await
            {
                Err(_) => {
                    return IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear);
                }
                Ok(outcome) => outcome,
            };
            match outcome {
                WebhookEffectOutcome::Completed | WebhookEffectOutcome::Permanent(_) => {}
                WebhookEffectOutcome::Stale => return IntentExecution::Stale,
                WebhookEffectOutcome::Retryable(_) => {
                    return IntentExecution::Retryable(CallTeardownRetryReason::MujiPresenceClear);
                }
            }
        }
        return IntentExecution::Done;
    }

    let Some(executor) = executor else {
        return IntentExecution::Retryable(CallTeardownRetryReason::LiveKitExecutorUnavailable);
    };
    let target = match &intent.target {
        TeardownTarget::Participant {
            identity,
            participant_sid,
        } => TeardownTargetLite::Participant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: participant_sid.clone(),
        },
        TeardownTarget::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => TeardownTargetLite::RemovedParticipant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: participant_sid.clone(),
            cause: *cause,
        },
        TeardownTarget::DisplacedParticipant {
            identity,
            participant_sid,
            ..
        } => TeardownTargetLite::DisplacedParticipant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: participant_sid.clone(),
        },
        TeardownTarget::Room => TeardownTargetLite::Room,
        TeardownTarget::MujiPresenceClear { .. }
        | TeardownTarget::MucAuthorizationRecheck { .. }
        | TeardownTarget::MujiPresenceClearOnly { .. }
        | TeardownTarget::MujiRoomSweep { .. }
        | TeardownTarget::CallThreadEndRetry { .. } => {
            return IntentExecution::Done;
        }
    };
    // The executor re-checks `session` against the live binding
    // immediately before the destructive admin call (#1608), so a
    // rebind racing this drain cannot eject the newer session.
    let lite = CallTeardownIntentLite {
        call_id: intent.call_id.clone(),
        binding_id: intent.binding_id,
        target,
        generation: intent.generation,
        room_sid: intent.room_sid.clone(),
        session: intent.session.clone(),
        occupant_session: intent.occupant,
        unbound_occupant: intent.unbound_occupant,
    };
    let executed = if let Some(manager) = state.deps.app_state.call_binding_manager() {
        // The durable operation claim, rather than a tenant-wide writer
        // transaction, fences a remote replica during provider I/O. Busy
        // claims/quarantine are not failed execution attempts.
        let result = if matches!(
            &intent.target,
            TeardownTarget::RemovedParticipant { .. }
                | TeardownTarget::DisplacedParticipant {
                    cause: super::RetirementCause::Displaced,
                    ..
                }
        ) {
            manager.execute_removal(&lite, &job.intent_id).await
        } else {
            manager.execute_teardown(&lite, &job.intent_id).await
        };
        match result {
            Err(crate::call_binding_runtime::CallBindingManagerError::Authority(
                crate::call_binding_authority::CallBindingAuthorityError::ProviderOperationBusy,
            )) => return IntentExecution::Unattempted,
            result => result.map_err(|error| error.to_string()),
        }
    } else {
        executor
            .execute(&lite)
            .await
            .map_err(|error| error.to_string())
    };
    match executed {
        Ok(TeardownExecution::Executed) => IntentExecution::Done,
        Ok(TeardownExecution::StaleGeneration) => IntentExecution::Stale,
        Ok(TeardownExecution::Occupied)
            if matches!(&intent.target, TeardownTarget::DisplacedParticipant { .. }) =>
        {
            IntentExecution::Retryable(CallTeardownRetryReason::LiveKitRetirementUncertain)
        }
        Ok(TeardownExecution::Occupied) => {
            IntentExecution::Retryable(CallTeardownRetryReason::LiveKitOccupied)
        }
        Err(error) => {
            tracing::warn!(
                call_id = %intent.call_id,
                %error,
                "durable LiveKit teardown attempt failed; scheduling retry"
            );
            IntentExecution::Retryable(CallTeardownRetryReason::LiveKitAdmin)
        }
    }
}

/// A historical kick is not evidence that the same identity is still absent.
/// Check the authoritative actor only after acquiring the per-identity
/// provider reservation, which refuses a newer credential for that identity
/// until this check and its bounded provider operation have finished.
async fn execute_muc_authorization_recheck(
    state: &WebSocketState,
    job: &CallTeardownJob,
    room_jid: &BareJid,
    identity: &jid::FullJid,
    cause: super::AuthorizationRecheckCause,
) -> IntentExecution {
    use super::AuthorizationRecheckCause;
    use crate::call_binding_authority::RecheckedProviderAction;
    use crate::server::routes::websocket::muc_call_sfu::{derive_current_voice, VoiceDerivation};
    use waddle_sfu::MediaCapabilities;
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return IntentExecution::Stale;
    };
    // Without a bound provider, absence of a registry entry proves nothing.
    // The caller normally resolves it before reaching this executor.
    let Some(binding_id) = job.intent.binding_id else {
        return IntentExecution::Unattempted;
    };
    let occupant = job.intent.occupant;
    let target = if occupant.is_some() {
        // A confirmed media advertisement clear carries the media generation.
        // Require LiveKit to echo that exact generation, not just its identity.
        TeardownTargetLite::DisplacedParticipant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: None,
        }
    } else if let AuthorizationRecheckCause::Removal(cause) = cause {
        TeardownTargetLite::RemovedParticipant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: None,
            cause,
        }
    } else {
        TeardownTargetLite::Participant {
            identity: Identity::from_jid(identity.clone()),
            participant_sid: None,
        }
    };
    let lite = CallTeardownIntentLite {
        call_id: job.intent.call_id.clone(),
        binding_id: Some(binding_id),
        target,
        generation: None,
        room_sid: job.intent.room_sid.clone(),
        session: None,
        occupant_session: occupant,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
    };
    let mut expected_voice = None;
    let teardown_action = || match cause {
        AuthorizationRecheckCause::Removal(_) => RecheckedProviderAction::RemoveParticipant,
        AuthorizationRecheckCause::VoluntaryDeparture => RecheckedProviderAction::VoluntaryTeardown,
        AuthorizationRecheckCause::Legacy | AuthorizationRecheckCause::VoiceConvergence => {
            RecheckedProviderAction::Teardown
        }
    };
    // Once logical authorization has ended, clear the exact provider's local
    // registration and revoke its locally minted credentials under the same
    // identity reservation. No second provider RPC: the durable intent owns
    // that. A teardown whose binding's provider is gone waits as occupied.
    let settle_local_registration = |outcome: RecheckedProviderAction| {
        if !matches!(
            outcome,
            RecheckedProviderAction::Teardown
                | RecheckedProviderAction::VoluntaryTeardown
                | RecheckedProviderAction::RemoveParticipant
        ) {
            return outcome;
        }
        let media_identity = Identity::from_jid(identity.clone());
        let mut observed = ObservedCallSids::new(job.intent.room_sid.clone(), None);
        observed.binding_id = Some(binding_id);
        manager
            .router()
            .with_binding_service(&job.intent.call_id, binding_id, |sfu| {
                if let Some(expected) = occupant {
                    let _ = sfu.note_participant_left_if_occupant_matches(
                        &job.intent.call_id,
                        &media_identity,
                        Some(&observed),
                        expected,
                        waddle_sfu::UnboundOccupantPolicy::Keep,
                        waddle_sfu::SidEvidence::NotSignaling,
                    );
                } else {
                    let _ = sfu.note_participant_left(
                        &job.intent.call_id,
                        &media_identity,
                        Some(&observed),
                    );
                }
            })
            .map_or(
                RecheckedProviderAction::Skip(TeardownExecution::Occupied),
                |()| outcome,
            )
    };
    let authorize = async {
        let registry = state.room_registry_of(room_jid);
        let authority = || {
            registry
                .ask(GetTerminalMujiRoomAuthority {
                    room_jid: room_jid.clone(),
                })
                .reply_timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT)
        };
        let actor = match authority().await {
            Ok(TerminalMujiRoomAuthority::Local(actor)) => actor,
            // Loaded nowhere: MUC occupancy lives only in a loaded room, and
            // a call participant must be an occupant, so a durable removal
            // stands. Proven again just before the provider action, so a room
            // loaded and rejoined meanwhile wins (#3725). Every other cause
            // waits for the room: right after a restart no room is loaded,
            // and a voice change or a voluntary leave whose newer Muji
            // advertisement the restart lost must not remove a participant
            // who is still entitled. Only a standalone registry answers
            // Absent; a clustered one answers Pending for an unclaimed room.
            Ok(TerminalMujiRoomAuthority::Absent) => {
                if !matches!(cause, AuthorizationRecheckCause::Removal(_))
                    || !matches!(authority().await, Ok(TerminalMujiRoomAuthority::Absent))
                {
                    return RecheckedProviderAction::Skip(TeardownExecution::Occupied);
                }
                return settle_local_registration(teardown_action());
            }
            Ok(TerminalMujiRoomAuthority::Pending) | Err(_) => {
                return RecheckedProviderAction::Skip(TeardownExecution::Occupied);
            }
        };
        let outcome = match derive_current_voice(state, room_jid, identity).await {
            VoiceDerivation::NotOccupant => teardown_action(),
            VoiceDerivation::NoLocalRoomActor | VoiceDerivation::LookupFailed => {
                RecheckedProviderAction::Skip(TeardownExecution::Occupied)
            }
            VoiceDerivation::Occupant(voice) => {
                let Some(expected) = occupant else {
                    // A moderation obligation also covers voice changes.
                    // A seated (including returned) participant is entitled
                    // to their current voice, not an old kick or grant delta.
                    expected_voice = Some(voice);
                    if !matches!(authority().await, Ok(TerminalMujiRoomAuthority::Local(current)) if current.id() == actor.id())
                    {
                        return RecheckedProviderAction::Skip(TeardownExecution::Occupied);
                    }
                    return RecheckedProviderAction::UpdateCapabilities(
                        MediaCapabilities::from_muc_voice(voice),
                    );
                };
                // A voluntary Muji leave does not remove the MUC seat. The
                // exact occupant must still have no newer advertisement.
                let Ok(snapshot) = actor
                    .ask(waddle_xmpp::muc::room_actor::GetSnapshot)
                    .reply_timeout(ROOM_OWNERSHIP_LOOKUP_TIMEOUT)
                    .await
                else {
                    return RecheckedProviderAction::Skip(TeardownExecution::Occupied);
                };
                let Some(current) = snapshot.room.find_occupant_by_real_jid(identity) else {
                    return teardown_action();
                };
                if snapshot.room.session_generation(identity) != Some(expected)
                    || snapshot
                        .room
                        .muji_for_session(&current.nick, identity)
                        .is_some()
                {
                    return RecheckedProviderAction::Skip(TeardownExecution::StaleGeneration);
                }
                teardown_action()
            }
        };
        if matches!(
            &outcome,
            RecheckedProviderAction::Teardown
                | RecheckedProviderAction::VoluntaryTeardown
                | RecheckedProviderAction::RemoveParticipant
        ) && !matches!(authority().await, Ok(TerminalMujiRoomAuthority::Local(current)) if current.id() == actor.id())
        {
            return RecheckedProviderAction::Skip(TeardownExecution::Occupied);
        }
        settle_local_registration(outcome)
    };
    match manager
        .execute_teardown_rechecked(&lite, &job.intent_id, authorize)
        .await
    {
        Ok(TeardownExecution::Executed) => {
            // A room authority can change voice during provider I/O. Never
            // complete an old authorization obligation if a newer decision
            // won that race; derive it again on the next pass.
            if let Some(voice) = expected_voice {
                if derive_current_voice(state, room_jid, identity).await
                    != VoiceDerivation::Occupant(voice)
                {
                    return IntentExecution::Unattempted;
                }
            }
            IntentExecution::Done
        }
        Ok(TeardownExecution::StaleGeneration) => IntentExecution::Stale,
        Ok(TeardownExecution::Occupied)
        | Err(crate::call_binding_runtime::CallBindingManagerError::Authority(
            crate::call_binding_authority::CallBindingAuthorityError::ProviderOperationBusy,
        )) => IntentExecution::Unattempted,
        Err(error) => {
            tracing::warn!(call_id = %job.intent.call_id, %error,
                "bound authorization recheck could not reach media; retaining obligation");
            IntentExecution::Retryable(CallTeardownRetryReason::LiveKitAdmin)
        }
    }
}

#[cfg(test)]
mod terminal_claim_tests {
    use super::*;
    use crate::call_teardown_outbox::CallTeardownStatus;
    use crate::db::Database;
    use waddle_sfu::{CallBindingId, UnboundOccupantPolicy};

    #[tokio::test]
    async fn cancelling_owner_cleanup_releases_exact_claim_for_immediate_retry() {
        let database = Database::in_memory("cancel-terminal-muji-claim")
            .await
            .expect("database");
        let store = Arc::new(
            CallTeardownOutboxStore::try_new(database)
                .await
                .expect("store"),
        );
        let room: BareJid = "room@muc.example.test".parse().expect("room");
        let call_id = CallId::try_new(room.to_string()).expect("call");
        let intent_id = store
            .enqueue(CallTeardownIntent {
                call_id: call_id.clone(),
                binding_id: Some(CallBindingId::from_uuid(uuid::Uuid::new_v4())),
                target: TeardownTarget::MujiRoomSweep {
                    room_jid: room,
                    expected_admission_ms: Some(10),
                },
                generation: None,
                occupant: None,
                unbound_occupant: UnboundOccupantPolicy::Keep,
                room_sid: None,
                session: None,
            })
            .await
            .expect("terminal job");
        let ready = Arc::new(tokio::sync::Notify::new());
        let task = {
            let store = Arc::clone(&store);
            let call_id = call_id.clone();
            let ready = Arc::clone(&ready);
            tokio::spawn(async move {
                let _claim = claim_terminal_sweep(store, call_id)
                    .await
                    .expect("claim")
                    .expect("job");
                ready.notify_one();
                std::future::pending::<()>().await;
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), ready.notified())
            .await
            .expect("claimed");
        assert_eq!(
            store.find(&intent_id).await.unwrap().unwrap().status,
            CallTeardownStatus::InProgress
        );
        task.abort();
        assert!(task.await.expect_err("cancelled").is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if store.find(&intent_id).await.unwrap().unwrap().status
                    == CallTeardownStatus::Queued
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled claim released without five-minute expiry");
        let mut retry = claim_terminal_sweep(store.clone(), call_id)
            .await
            .unwrap()
            .expect("owner retries immediately");
        assert!(store.mark_done(&retry.job).await.unwrap());
        retry.armed = false;
    }
}
