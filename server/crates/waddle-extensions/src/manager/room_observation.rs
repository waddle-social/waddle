//! Room-message observer selection, invocation, and outcome classification.

use super::{Arc, BareJid, Digest, DisplayText, ExtensionEffect, ExtensionManager, Sha256};
use crate::actor::ObservationInvocationError;
use crate::types::ExtensionResponse;
use crate::types::{
    ConfiguredRoomObserver, ObservationFailure, ObservationSkip, RoomMessageObserve,
    RoomMessageSource, RoomObservationOutcome, RoomObservationResult, RoomObservationSubscription,
};

impl ExtensionManager {
    /// Clone the loaded observers' frozen configuration identities, scopes, generations,
    /// and concurrency limits.
    #[must_use]
    pub fn configured_room_observers(&self) -> Vec<ConfiguredRoomObserver> {
        self.actors
            .iter()
            .filter_map(|actor| actor.room_observer().cloned())
            .collect()
    }

    /// Observers whose scope selects `room`. The caller supplies an authoritative hosted room
    /// and has already established that the room belongs to the tenant that owns this manager:
    /// scope alone, notably `AllHostedRooms`, carries no tenant check.
    #[must_use]
    pub fn room_observation_subscriptions(
        &self,
        room: &BareJid,
    ) -> Vec<RoomObservationSubscription> {
        self.configured_room_observers()
            .into_iter()
            .filter(|observer| observer.scope.includes(room))
            .map(|observer| RoomObservationSubscription {
                plugin: observer.plugin,
                generation: observer.generation,
                identity: observer.identity,
                room: room.clone(),
            })
            .collect()
    }

    /// Validate the subscription, source room, body digest, timestamp, and origin ID,
    /// then invoke a durable observer and classify its completion or retry outcome.
    pub async fn observe_room_message(
        &self,
        subscription: &RoomObservationSubscription,
        source: RoomMessageSource,
        body: DisplayText,
    ) -> RoomObservationOutcome {
        self.observe_room_message_bound(subscription, source, body, None)
            .await
    }

    /// Validate and invoke a durable observer with server-owned delivery authority kept
    /// outside the guest event payload.
    pub async fn observe_room_message_with_delivery(
        &self,
        subscription: &RoomObservationSubscription,
        source: RoomMessageSource,
        body: DisplayText,
        capability: Arc<dyn crate::host_tools::ExtensionDeliveryCapability>,
    ) -> RoomObservationOutcome {
        self.observe_room_message_bound(subscription, source, body, Some(capability))
            .await
    }

    async fn observe_room_message_bound(
        &self,
        subscription: &RoomObservationSubscription,
        source: RoomMessageSource,
        body: DisplayText,
        delivery: Option<Arc<dyn crate::host_tools::ExtensionDeliveryCapability>>,
    ) -> RoomObservationOutcome {
        let Some(actor) = self.actors.iter().find(|actor| {
            actor.room_observer().is_some_and(|current| {
                current.plugin == subscription.plugin
                    && current.generation == subscription.generation
                    && current.identity == subscription.identity
                    && current.scope.includes(&subscription.room)
            })
        }) else {
            return RoomObservationOutcome::NotApplicable(ObservationSkip::SubscriptionUnavailable);
        };
        if source.room != subscription.room
            || source.body_digest.as_str() != hex::encode(Sha256::digest(body.as_str().as_bytes()))
            || chrono::DateTime::parse_from_rfc3339(source.observed_at.as_str()).is_err()
        {
            return RoomObservationOutcome::PermanentFailure(ObservationFailure::SourceMismatch);
        }
        if source
            .origin_id
            .as_ref()
            .is_none_or(|id| id.as_str().trim().is_empty())
        {
            return RoomObservationOutcome::NotApplicable(ObservationSkip::MissingOriginId);
        }
        let waddle_id = self
            .tenant_id
            .as_ref()
            .and_then(|t| crate::types::WaddleId::try_new(t.as_str().to_owned()).ok())
            .or_else(|| {
                crate::types::WaddleId::try_new(source.room.domain().as_str().to_owned()).ok()
            })
            .expect("room domain or tenant id is non-empty");
        match actor
            .observe_room_message(waddle_id, RoomMessageObserve { source, body }, delivery)
            .await
        {
            Ok(response) => {
                validated_observation_result(response, |effect| actor.validate_effect(effect))
            }
            Err(error) => invocation_failure(error),
        }
    }
}

fn invocation_failure(error: ObservationInvocationError) -> RoomObservationOutcome {
    use crate::actor::ObservationInvocationError;
    match error {
        ObservationInvocationError::NotInvoked => RoomObservationOutcome::NotInvoked,
        ObservationInvocationError::Invoked(
            error @ (ObservationFailure::TemporaryFailure
            | ObservationFailure::DeadlineExceeded
            | ObservationFailure::RuntimeFailure
            | ObservationFailure::ResourceLimit),
        ) => RoomObservationOutcome::UnresolvedFailure(error),
        ObservationInvocationError::Invoked(error) => {
            RoomObservationOutcome::PermanentFailure(error)
        }
    }
}

fn validated_observation_result(
    response: ExtensionResponse,
    validate: impl Fn(&ExtensionEffect) -> bool,
) -> RoomObservationOutcome {
    let mut payloads = Vec::new();
    for effect in response.effects {
        if !validate(&effect) {
            return RoomObservationOutcome::PermanentFailure(ObservationFailure::InvalidResult);
        }
        match effect {
            ExtensionEffect::PublishRoomResult(payload) if payloads.is_empty() => {
                payloads.push(payload)
            }
            ExtensionEffect::Noop => {}
            _ => {
                return RoomObservationOutcome::PermanentFailure(ObservationFailure::InvalidResult);
            }
        }
    }
    RoomObservationOutcome::Completed(RoomObservationResult {
        payloads,
        usage: response.usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExtensionPayload, ExtensionResponse, PayloadNamespace, XmlElement};

    #[test]
    fn only_pre_invocation_admission_failure_can_retry_without_waiting_for_lease() {
        use crate::actor::ObservationInvocationError;
        assert_eq!(
            invocation_failure(ObservationInvocationError::NotInvoked),
            RoomObservationOutcome::NotInvoked
        );
        for failure in [
            ObservationFailure::TemporaryFailure,
            ObservationFailure::DeadlineExceeded,
            ObservationFailure::RuntimeFailure,
            ObservationFailure::ResourceLimit,
        ] {
            assert_eq!(
                invocation_failure(ObservationInvocationError::Invoked(failure)),
                RoomObservationOutcome::UnresolvedFailure(failure)
            );
        }
        assert_eq!(
            invocation_failure(ObservationInvocationError::Invoked(
                ObservationFailure::Denied
            )),
            RoomObservationOutcome::PermanentFailure(ObservationFailure::Denied)
        );
    }

    fn result_effect() -> ExtensionEffect {
        let namespace = PayloadNamespace::try_new("urn:test:room-result").expect("namespace");
        ExtensionEffect::PublishRoomResult(
            ExtensionPayload::try_new(
                namespace.clone(),
                XmlElement::try_new(namespace, "result", vec![], vec![]).expect("element"),
            )
            .expect("payload"),
        )
    }

    #[test]
    fn observation_outputs_reject_undeclared_results_and_unrelated_effects() {
        let response = |effects| ExtensionResponse {
            effects,
            usage: None,
        };
        assert_eq!(
            validated_observation_result(response(vec![result_effect()]), |_| false),
            RoomObservationOutcome::PermanentFailure(ObservationFailure::InvalidResult)
        );
        assert_eq!(
            validated_observation_result(
                response(vec![ExtensionEffect::HostWarning(
                    DisplayText::try_new("guest error").expect("text")
                )]),
                |_| true
            ),
            RoomObservationOutcome::PermanentFailure(ObservationFailure::InvalidResult)
        );
        assert_eq!(
            validated_observation_result(response(vec![result_effect(), result_effect()]), |_| {
                true
            }),
            RoomObservationOutcome::PermanentFailure(ObservationFailure::InvalidResult)
        );
        assert!(
            matches!(validated_observation_result(response(vec![result_effect()]), |_| true),
            RoomObservationOutcome::Completed(RoomObservationResult { payloads, .. }) if payloads.len() == 1)
        );
    }
}
