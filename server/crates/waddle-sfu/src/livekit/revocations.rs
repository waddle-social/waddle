use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dashmap::DashMap;

use super::{credential_snapshot, LiveKitSfu};
use crate::call::{
    CallBindingId, CallId, CallTeardownIntentLite, Identity, ParticipantRemovalCause,
    TeardownTargetLite,
};
use crate::revocation::{
    JtiHash, RevokedJoinToken, RevokedTokenBatch, RevokedTokenReceipt, RevokedTokenSink,
};
use crate::token::{IssuedJti, Jti};
use crate::{AdminCallObserver, AdminCallSite, LiveParticipant, UnboundOccupantPolicy};

const REVOCATION_COMMIT_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) type PendingEjections =
    DashMap<(CallId, Identity, Option<CallBindingId>), HashSet<RevokedJoinToken>>;

#[derive(Default)]
pub(super) struct RevocationReporter {
    sinks: DashMap<CallBindingId, Arc<dyn RevokedTokenSink>>,
    pending: DashMap<(CallBindingId, Identity), Vec<RevokedTokenReceipt>>,
    observer: Option<Arc<dyn AdminCallObserver>>,
}

impl RevocationReporter {
    pub(super) fn with_observer(observer: Arc<dyn AdminCallObserver>) -> Self {
        Self {
            observer: Some(observer),
            ..Self::default()
        }
    }

    pub(super) fn report(&self, batch: RevokedTokenBatch) {
        let key = (batch.binding_id, batch.identity.clone());
        let receipt = if let Some(sink) = self.sinks.get(&batch.binding_id) {
            sink.submit(batch)
        } else {
            tracing::warn!(
                call_id = %batch.call_id,
                binding_id = %batch.binding_id,
                "revoked join credential has no tenant writer"
            );
            if let Some(observer) = &self.observer {
                observer.revocation_sink_missing();
            }
            RevokedTokenReceipt::unavailable()
        };
        let mut pending = self.pending.entry(key).or_default();
        pending.retain(|receipt| !receipt.is_committed());
        pending.push(receipt);
    }

    pub(super) fn wait(
        &self,
        binding_id: Option<CallBindingId>,
        identity: &Identity,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let receipts = binding_id
            .and_then(|id| self.pending.get(&(id, identity.clone())))
            .map(|pending| pending.value().clone())
            .unwrap_or_default();
        Box::pin(async move {
            tokio::time::timeout(REVOCATION_COMMIT_TIMEOUT, async {
                for receipt in receipts {
                    if !receipt.committed().await {
                        return false;
                    }
                }
                true
            })
            .await
            .unwrap_or(false)
        })
    }

    pub(super) fn sweep(&self) {
        self.pending.retain(|_, receipts| {
            receipts.retain(|receipt| !receipt.is_committed());
            !receipts.is_empty()
        });
    }

    pub(super) fn release(&self, binding_id: CallBindingId) {
        self.sinks.remove(&binding_id);
        self.pending
            .retain(|(binding, _), _| *binding != binding_id);
    }
}

impl LiveKitSfu {
    pub(super) fn stage_departed_credential(
        &self,
        call_id: &CallId,
        binding_id: CallBindingId,
        identity: &Identity,
        jti_hash: &JtiHash,
        observed_at: DateTime<Utc>,
    ) {
        let _guard = self
            .binding_changes
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        if self.binding_id(call_id) != Some(binding_id) {
            return;
        }
        let credentials = credential_snapshot(&self.credentials);
        // The credential was minted before departure. Adding the full SFU
        // TTL can overestimate its expiry, and call end clears the rows.
        let expires_at = observed_at.min(Utc::now()) + credentials.config.effective_token_ttl(None);
        self.arm_pending_revocation_eject(
            call_id,
            identity,
            Some(binding_id),
            vec![RevokedJoinToken {
                jti_hash: jti_hash.clone(),
                expires_at,
            }],
        );
    }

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
        self.pending_revocation_ejects
            .entry((call_id.clone(), identity.clone(), binding_id))
            .or_default()
            .extend(tokens.iter().cloned());
        if let Some(binding_id) = binding_id {
            self.revocation_reporter.report(RevokedTokenBatch {
                call_id: call_id.clone(),
                binding_id,
                identity: identity.clone(),
                tokens,
            });
        }
    }

    pub(crate) fn has_pending_revoked_hash(
        &self,
        call_id: &CallId,
        binding_id: CallBindingId,
        identity: &Identity,
        hash: &JtiHash,
    ) -> bool {
        self.pending_revocation_ejects
            .get(&(call_id.clone(), identity.clone(), Some(binding_id)))
            .is_some_and(|tokens| tokens.iter().any(|token| &token.jti_hash == hash))
    }

    /// Retired issuance history still needs exact-token enforcement.
    pub(super) fn retire_issued_credential(
        &self,
        call_id: &CallId,
        identity: &Identity,
        issued: IssuedJti,
    ) {
        if let Some(binding_id) = issued.binding_id {
            self.arm_pending_revocation_eject(
                call_id,
                identity,
                Some(binding_id),
                vec![issued.revocation()],
            );
        }
        self.revoked.insert(issued.jti, issued.exp);
    }

    /// A bound removal requires the provider to prove the credential and SID.
    pub(super) fn schedule_observed_revocation_eject(
        &self,
        call_id: &CallId,
        participant: &LiveParticipant,
    ) {
        let Some(binding_id) = self.binding_id(call_id) else {
            self.schedule_pending_revocation_eject_if_needed(call_id, &participant.identity);
            return;
        };
        if !participant.jti_hash.as_ref().is_some_and(|hash| {
            self.has_pending_revoked_hash(call_id, binding_id, &participant.identity, hash)
        }) {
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
        let empty = bucket.get().is_empty();
        if empty {
            self.last_minted_at.remove(&key);
        }
        if let Some(binding_id) = issued.binding_id {
            // The exact hash can be revoked while a replacement token remains usable.
            let token = issued.revocation();
            self.arm_pending_revocation_eject(
                call_id,
                identity,
                Some(binding_id),
                vec![token.clone()],
            );
            if empty {
                bucket.remove();
            } else {
                drop(bucket);
            }
            self.probe_revoked_credential(call_id.clone(), identity.clone(), binding_id, token);
            return;
        }
        if !empty {
            return;
        }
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
        self.arm_pending_revocation_eject(call_id, identity, None, vec![issued.revocation()]);
        bucket.remove();
        self.schedule_revocation_eject(call_id, identity);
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
            cause: ParticipantRemovalCause::ObservedRevokedCredential,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    })
}
