use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use dashmap::DashMap;
use tokio::sync::watch;

use super::{LiveKitSfu, ParticipantKey};
use crate::call::{
    CallBindingId, CallId, CallTeardownIntentLite, Identity, ParticipantRemovalCause,
    TeardownTargetLite,
};
use crate::revocation::{RevokedJoinToken, RevokedTokenBatch, RevokedTokenSink};
use crate::token::Jti;
use crate::{AdminCallSite, LiveParticipant, UnboundOccupantPolicy};

pub(super) struct PendingEjection {
    pub(super) binding_id: Option<CallBindingId>,
    pub(super) tokens: Vec<RevokedJoinToken>,
}

#[derive(Default)]
pub(super) struct RevocationReporter {
    sinks: DashMap<CallBindingId, Arc<dyn RevokedTokenSink>>,
    pending: DashMap<ParticipantKey, Vec<watch::Receiver<bool>>>,
}

impl RevocationReporter {
    pub(super) fn report(&self, batch: RevokedTokenBatch) {
        let key = (batch.call_id.clone(), batch.identity.clone());
        let receipt = self
            .sinks
            .get(&batch.binding_id)
            .and_then(|sink| sink.submit(batch));
        if let Some(receipt) = receipt {
            let mut pending = self.pending.entry(key).or_default();
            pending.retain(in_flight);
            pending.push(receipt);
        }
    }

    pub(super) fn wait(
        &self,
        call_id: &CallId,
        identity: &Identity,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let receipts = self
            .pending
            .get(&(call_id.clone(), identity.clone()))
            .map(|pending| pending.value().clone())
            .unwrap_or_default();
        Box::pin(async move {
            for mut receipt in receipts {
                let _ = receipt.wait_for(|committed| *committed).await;
            }
        })
    }

    pub(super) fn sweep(&self) {
        self.pending.retain(|_, receipts| {
            receipts.retain(in_flight);
            !receipts.is_empty()
        });
    }

    pub(super) fn release(&self, call_id: &CallId, binding_id: CallBindingId) {
        self.sinks.remove(&binding_id);
        self.pending.retain(|(call, _), _| call != call_id);
    }
}

fn in_flight(receipt: &watch::Receiver<bool>) -> bool {
    let committed = *receipt.borrow();
    !committed && receipt.has_changed().is_ok()
}

impl LiveKitSfu {
    pub(crate) fn bind_revoked_token_sink(
        &self,
        binding_id: CallBindingId,
        sink: Arc<dyn RevokedTokenSink>,
    ) {
        self.revocation_reporter
            .sinks
            .entry(binding_id)
            .or_insert(sink);
    }

    pub(super) fn arm_pending_revocation_eject(
        &self,
        call_id: &CallId,
        identity: &Identity,
        binding_id: Option<CallBindingId>,
        tokens: Vec<RevokedJoinToken>,
    ) {
        if tokens.is_empty() {
            return;
        }
        if let Some(binding_id) = binding_id {
            self.revocation_reporter.report(RevokedTokenBatch {
                call_id: call_id.clone(),
                binding_id,
                identity: identity.clone(),
                tokens: tokens.clone(),
            });
        }
        self.pending_revocation_ejects.insert(
            (call_id.clone(), identity.clone()),
            PendingEjection { binding_id, tokens },
        );
    }

    /// A new credential can come from another replica. The bound fast path
    /// requires the provider to prove the token and participant SID.
    pub(super) fn schedule_observed_revocation_eject(
        &self,
        call_id: &CallId,
        participant: &LiveParticipant,
    ) {
        let Some(binding_id) = self.binding_id(call_id) else {
            self.schedule_pending_revocation_eject_if_needed(call_id, &participant.identity);
            return;
        };
        let Some(hash) = &participant.jti_hash else {
            return;
        };
        let key = (call_id.clone(), participant.identity.clone());
        let now = Utc::now().timestamp();
        if participant.binding_id != Some(binding_id)
            || !self
                .pending_revocation_ejects
                .get(&key)
                .is_some_and(|pending| {
                    pending.binding_id == Some(binding_id)
                        && pending.tokens.iter().any(|token| {
                            &token.jti_hash == hash && token.expires_at.timestamp() > now
                        })
                })
        {
            return;
        }
        self.teardown_reporter
            .report(observed_revocation(call_id, binding_id, participant));
    }

    /// The join might already have happened. Check once on its bound SFU.
    /// The webhook and reconciliation handle absence and failed probes.
    fn probe_revoked_credential(
        &self,
        call_id: CallId,
        identity: Identity,
        binding_id: CallBindingId,
        token: RevokedJoinToken,
    ) {
        let (Some(runtime), Ok(permit)) = (
            &self.runtime,
            Arc::clone(&self.admin_permits).try_acquire_owned(),
        ) else {
            return;
        };
        let admin = self.admin();
        let reporter = self.teardown_reporter.clone();
        runtime.spawn(async move {
            let _permit = permit;
            let Ok(occupancy) = admin
                .room_occupancy(AdminCallSite::AuthorizationRevoked, &call_id)
                .await
            else {
                return;
            };
            if token.expires_at.timestamp() <= Utc::now().timestamp() {
                return;
            }
            reporter.report(occupancy.waddle.iter().filter_map(|participant| {
                if participant.identity != identity
                    || participant.jti_hash.as_ref() != Some(&token.jti_hash)
                {
                    return None;
                }
                observed_revocation(&call_id, binding_id, participant)
            }));
        });
    }

    pub(super) fn revoke_credential(&self, call_id: &CallId, identity: &Identity, jti: &Jti) {
        let key = (call_id.clone(), identity.clone());
        let dashmap::Entry::Occupied(mut bucket) = self.issued.entry(key.clone()) else {
            return;
        };
        // A bounced stanza carries an unverified JTI. Only a locally issued
        // credential can create a revocation record.
        let Some(position) = bucket.get().iter().position(|token| token.jti == *jti) else {
            return;
        };
        let issued = bucket.get_mut().remove(position);
        self.revoked.insert(jti.clone(), issued.exp);
        if !bucket.get().is_empty() {
            return;
        }
        self.last_minted_at.remove(&key);
        if issued.protected_from_empty_bucket_eject {
            bucket.remove();
            tracing::warn!(
                call_id = %call_id,
                identity = %identity.as_livekit_identity(),
                "Skipping empty-bucket revocation eject for participant restored without a locally minted token"
            );
            return;
        }
        // Stage under the issued bucket so duplicate bounces see the receipt.
        let token = issued.revocation();
        self.arm_pending_revocation_eject(
            call_id,
            identity,
            issued.binding_id,
            vec![token.clone()],
        );
        bucket.remove();
        if let Some(binding_id) = issued.binding_id {
            self.probe_revoked_credential(call_id.clone(), identity.clone(), binding_id, token);
        } else {
            self.schedule_revocation_eject(call_id, identity);
        }
    }
}

fn observed_revocation(
    call_id: &CallId,
    binding_id: CallBindingId,
    participant: &LiveParticipant,
) -> Option<CallTeardownIntentLite> {
    if participant.binding_id != Some(binding_id) {
        return None;
    }
    let participant_sid = participant.participant_sid.clone()?;
    Some(CallTeardownIntentLite {
        call_id: call_id.clone(),
        binding_id: Some(binding_id),
        target: TeardownTargetLite::RemovedParticipant {
            identity: participant.identity.clone(),
            participant_sid: Some(participant_sid),
            cause: ParticipantRemovalCause::AuthorizationRevoked,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    })
}
