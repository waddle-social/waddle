//! Durable departure barrier. Never hold a registry or routing guard over I/O.

use chrono::{DateTime, Utc};
use futures::future::{join_all, BoxFuture};
use std::sync::Arc;
use tokio::sync::watch;

use super::{
    CallId, CallTeardownIntentLite, ClearDisposition, Identity, LiveKitSfu, ObservedCallSids,
    ParticipantRemovalCause, PendingMediaRetirement, SessionGate, SessionScopedTeardown,
    SidGuardDisposition, SidObservationDirection, TeardownDisposition, TeardownExecution,
    TeardownFailureSink, TeardownPersistenceOutcome, TeardownTargetLite, UnboundOccupantPolicy,
};
use crate::{CallState, TeardownReceipt, TeardownResolution};

/// Only the exact unbound rows claimed by this worker can be settled.
pub type InlineCompletion = Box<dyn FnOnce(Vec<bool>) -> BoxFuture<'static, ()> + Send>;

pub enum HangupPersistence {
    Abandoned,
    Queued,
    Inline(InlineCompletion),
}

type BatchSink = dyn Fn(Vec<CallTeardownIntentLite>, bool) -> BoxFuture<'static, HangupPersistence>
    + Send
    + Sync;

/// The owning deployment supplies atomic writes and a scope spanning the
/// entire reporter task, including time before its first poll.
#[derive(Clone)]
pub struct TeardownOutbox {
    pub report: TeardownFailureSink,
    pub persist: Arc<BatchSink>,
    pub track: Arc<dyn Fn() -> Box<dyn Send> + Send + Sync>,
}

pub(super) struct Departure {
    pub(super) participant: CallTeardownIntentLite,
    pub(super) revision: Option<uuid::Uuid>,
    pub(super) cutoff: DateTime<Utc>,
    pub(super) room: bool,
}

impl Departure {
    pub(super) fn matches_media(&self, state: &super::ParticipantState) -> bool {
        let sid = match &self.participant.target {
            TeardownTargetLite::Participant {
                participant_sid, ..
            }
            | TeardownTargetLite::RemovedParticipant {
                participant_sid, ..
            } => participant_sid,
            _ => return false,
        };
        (sid.is_none() || *sid == state.participant_sid)
            && state.participant_sid_contested_at.is_none()
    }

    fn room_intent(&self) -> CallTeardownIntentLite {
        CallTeardownIntentLite {
            target: TeardownTargetLite::Room,
            occupant_session: None,
            session: None,
            unbound_occupant: UnboundOccupantPolicy::Keep,
            ..self.participant.clone()
        }
    }
}

impl LiveKitSfu {
    pub fn with_teardown_outbox(mut self, outbox: TeardownOutbox) -> Self {
        self.teardown_reporter.sink = Some(Arc::clone(&outbox.report));
        self.teardown_reporter.outbox = Some(outbox);
        self
    }

    pub(super) fn begin_departure(
        &self,
        call_id: &CallId,
        identity: &Identity,
        observed: Option<&ObservedCallSids>,
        gate: SessionGate<'_>,
        cause: Option<ParticipantRemovalCause>,
    ) -> SessionScopedTeardown {
        let now = Utc::now();
        let Some(entry) = self.calls.get(call_id) else {
            return if matches!(gate, SessionGate::Registration(_)) {
                SessionScopedTeardown::SessionMismatch
            } else {
                SessionScopedTeardown::Applied(TeardownDisposition::Applied(CallState::Active {
                    remaining: 0,
                }))
            };
        };
        if !gate.accepts(entry.participants.get(identity)) {
            return SessionScopedTeardown::SessionMismatch;
        }
        // SID learning must not mutate the registry before commit.
        let mut snapshot;
        let source = if observed.is_some() {
            snapshot = entry.value().clone();
            if Self::guard_and_learn_observed_sids(
                call_id,
                identity,
                &mut snapshot,
                observed,
                SidObservationDirection::Leave,
                now,
                gate,
            ) == SidGuardDisposition::StaleSid
            {
                return SessionScopedTeardown::Applied(TeardownDisposition::StaleSid);
            }
            &snapshot
        } else {
            entry.value()
        };
        let participant = source.participants.get(identity);
        let participant_sid = participant.and_then(|state| state.participant_sid.clone());
        let (presented, unbound_occupant) = match gate {
            SessionGate::Occupant {
                presented, unbound, ..
            } => (Some(presented), unbound),
            _ => (None, UnboundOccupantPolicy::Keep),
        };
        let departure = Departure {
            participant: CallTeardownIntentLite {
                call_id: call_id.clone(),
                binding_id: entry.binding_id,
                generation: Some(entry.generation),
                room_sid: source.room_sid.clone(),
                target: match cause {
                    Some(cause) => TeardownTargetLite::RemovedParticipant {
                        identity: identity.clone(),
                        participant_sid,
                        cause,
                    },
                    None => TeardownTargetLite::Participant {
                        identity: identity.clone(),
                        participant_sid,
                    },
                },
                occupant_session: participant
                    .and_then(|state| state.occupant_session)
                    .or(presented),
                session: participant.and_then(|state| state.session.clone()),
                unbound_occupant,
            },
            revision: entry
                .participants
                .get(identity)
                .map(|state| state.signaling_revision),
            cutoff: now,
            room: participant.is_some() && entry.participants.len() == 1,
        };
        let key = (departure.participant.clone(), departure.revision);
        let reporter = &self.teardown_reporter;
        let mut state = reporter
            .state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if let Some(existing) = state.departures.get(&key) {
            return SessionScopedTeardown::Applied(TeardownDisposition::Pending(existing.clone()));
        }
        let (completion, wait) = watch::channel(None);
        let receipt = TeardownReceipt(wait);
        state.departures.insert(key.clone(), receipt.clone());
        drop(entry);
        let service = self.clone();
        let identity = identity.clone();
        let observed = observed.cloned();
        state.jobs.push(Box::pin(async move {
            let result = service
                .commit_departure(departure, &identity, observed.as_ref())
                .await;
            let mut state = service
                .teardown_reporter
                .state
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            state.departures.remove(&key);
            completion.send_replace(Some(result));
        }));
        drop(state);
        reporter.dispatch(Vec::new());
        SessionScopedTeardown::Applied(TeardownDisposition::Pending(receipt))
    }

    async fn persist_departure(
        &self,
        intents: Vec<CallTeardownIntentLite>,
        inline: bool,
    ) -> HangupPersistence {
        let reporter = &self.teardown_reporter;
        let receipts: Vec<_> = {
            let mut state = reporter
                .state
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            intents
                .iter()
                .map(|intent| {
                    let receipt_id = uuid::Uuid::new_v4();
                    state.unpersisted.insert(intent.clone(), receipt_id);
                    PendingMediaRetirement {
                        intent: intent.clone(),
                        receipt_id,
                    }
                })
                .collect()
        };
        let result = if let Some(outbox) = &reporter.outbox {
            (outbox.persist)(intents, inline).await
        } else if let Some(sink) = &reporter.sink {
            // Embedders with individual receipts must confirm every effect.
            if join_all(intents.into_iter().map(|intent| sink(intent)))
                .await
                .into_iter()
                .all(|result| result == TeardownPersistenceOutcome::Persisted)
            {
                if inline {
                    HangupPersistence::Inline(Box::new(|_| Box::pin(async {})))
                } else {
                    HangupPersistence::Queued
                }
            } else {
                HangupPersistence::Abandoned
            }
        } else {
            HangupPersistence::Abandoned
        };
        for receipt in receipts {
            reporter.acknowledge_media_retirement(&receipt);
        }
        result
    }

    async fn commit_departure(
        &self,
        mut departure: Departure,
        identity: &Identity,
        observed: Option<&ObservedCallSids>,
    ) -> TeardownResolution {
        let permit = if departure.participant.binding_id.is_none() {
            Arc::clone(&self.admin_permits).try_acquire_owned().ok()
        } else {
            None
        };
        let mut intents = vec![departure.participant.clone()];
        if departure.room {
            intents.push(departure.room_intent());
        }
        let persistence = self
            .persist_departure(intents.clone(), permit.is_some())
            .await;
        if matches!(persistence, HangupPersistence::Abandoned) {
            return TeardownResolution::Abandoned;
        }
        let call_id = &departure.participant.call_id;
        let outcome = loop {
            match self.clear_local_state(
                call_id,
                identity,
                observed,
                SessionGate::Persisted(&departure),
            ) {
                ClearDisposition::NeedsRoom => {
                    // Another departure won the race. Do not remove the last
                    // registration until its extra obligation is durable.
                    if matches!(
                        self.persist_departure(vec![departure.room_intent()], false)
                            .await,
                        HangupPersistence::Abandoned
                    ) {
                        return TeardownResolution::Abandoned;
                    }
                    departure.room = true;
                }
                ClearDisposition::Cleared(outcome) => break outcome,
                // The registration changed while writing. Retire stale claims
                // immediately so an expired lease cannot evict a replacement.
                _ => {
                    if let HangupPersistence::Inline(settle) = persistence {
                        settle(vec![true; intents.len()]).await;
                    }
                    return TeardownResolution::Superseded;
                }
            }
        };
        if let (Some(permit), HangupPersistence::Inline(settle)) = (permit, persistence) {
            let executor = self.inline_teardown_executor();
            let departing = identity.clone();
            if let Some(runtime) = self.runtime.as_ref() {
                let tracker = self
                    .teardown_reporter
                    .outbox
                    .as_ref()
                    .map(|outbox| (outbox.track)());
                runtime.spawn(async move {
                    let _tracker = tracker;
                    let _permit = permit;
                    let mut results = Vec::with_capacity(intents.len());
                    for intent in intents {
                        let result = if matches!(intent.target, TeardownTargetLite::Room) {
                            executor
                                .delete_room_if_empty(
                                    &intent.call_id,
                                    Some(&departing),
                                    intent.binding_id,
                                    intent.generation,
                                    intent.room_sid.as_ref(),
                                )
                                .await
                        } else {
                            executor.execute(&intent).await
                        };
                        // Occupied also represents inconclusive SID evidence.
                        // Leave that row available for the regular fenced drain.
                        results.push(matches!(
                            result,
                            Ok(TeardownExecution::Executed | TeardownExecution::StaleGeneration)
                        ));
                    }
                    settle(results).await;
                });
            }
        }
        TeardownResolution::Applied(if outcome.was_present && outcome.emptied {
            CallState::Ended
        } else {
            CallState::Active {
                remaining: outcome.remaining,
            }
        })
    }
}
