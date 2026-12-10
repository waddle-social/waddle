use super::ObservationRuntimeError;
use crate::ingress::nested::{NestedContinuation, NestedOutcome};
use crate::ingress::IngressDecisionClass;
use crate::ingress_uow::{IngressUowError, RoomObservationRepository, Settle};
use crate::server::routes::interpret::plan_room_result;
use crate::server::routes::websocket::interpret_loop::build_interpret_deps;
use crate::server::routes::websocket::WebSocketState;
use std::sync::Arc;
use waddle_extensions::RoomObservationSubscription;

pub(super) async fn publish_pending(
    state: &Arc<WebSocketState>,
    subscription: &RoomObservationSubscription,
) -> Result<(), ObservationRuntimeError> {
    let authority = state.ingress_of(&subscription.room);
    let subscription = subscription.clone();
    let publication = authority
        .observation_write(move |write| {
            RoomObservationRepository::publication_in_write(
                write.transaction_mut(),
                &subscription,
                crate::time::now_ms(),
            )
            .map(Settle::Commit)
            .map_err(IngressUowError::from)
        })
        .await
        .map_err(|error| match error {
            IngressUowError::RoomObservation(error) => ObservationRuntimeError::Store(error),
            error => ObservationRuntimeError::Ingress(error),
        })?;
    let Some(publication) = publication else {
        return Ok(());
    };
    let observed_at = publication.source.observed_at.clone();
    let deps = build_interpret_deps(state, None);
    let submission = plan_room_result(&deps, publication).await?;
    let continuation = NestedContinuation::new(state.clone(), None, submission.sender.clone());
    let operation = authority
        .try_begin_nested()
        .map_err(|_| ObservationRuntimeError::AdmissionDeferred)?;
    match operation
        .commit_and_continue(submission, continuation)
        .await
    {
        NestedOutcome::Committed { .. } => {
            super::telemetry::published(&observed_at);
            Ok(())
        }
        NestedOutcome::Refused(crate::ingress::nested::NestedRefusal::Decision(
            IngressDecisionClass::PrincipalMissing,
        )) => Ok(()),
        NestedOutcome::Refused(_) => Err(ObservationRuntimeError::AdmissionDeferred),
    }
}
