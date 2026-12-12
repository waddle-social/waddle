//! Execute delivery obligations through the existing immediate operations.
use super::super::{route_to_connection, routing, Deps, FullJidDeliveryOutcome};
use super::delivery::{ExternalDeliveryEffect, PeerDeliveryKind};
use super::{EffectOutcome, ImmediateSink};
use std::collections::HashSet;

pub(crate) async fn execute(effect: ExternalDeliveryEffect, deps: &Deps<'_>) -> EffectOutcome {
    execute_with_received_at(effect, deps, None).await
}

/// Only detached custody consumes the timestamp; ordinary live sends keep
/// their existing transport behavior and never gain ledger append authority.
pub(crate) async fn execute_with_received_at(
    effect: ExternalDeliveryEffect,
    deps: &Deps<'_>,
    received_at: Option<chrono::DateTime<chrono::Utc>>,
) -> EffectOutcome {
    let mut immediate = deps.clone();
    immediate.effects = &ImmediateSink;
    match effect {
        ExternalDeliveryEffect::HostOwnedCopy { .. } => EffectOutcome::Completed,
        ExternalDeliveryEffect::UndeliverableBounce { reply } => {
            EffectOutcome::Frames(vec![*reply])
        }
        ExternalDeliveryEffect::SfuRevokeToken {
            call_id,
            identity,
            jti,
        } => {
            if let Some(sfu) = immediate.sfu {
                sfu.revoke_issued_token(&call_id, &identity, &jti);
                sfu.wait_for_revocation_persistence(&call_id, &identity)
                    .await;
            }
            EffectOutcome::Completed
        }
        ExternalDeliveryEffect::RouteToPeer {
            route_identity: _,
            jid,
            stanza,
            kind,
            call_setup,
        } => {
            let outcome = match kind {
                PeerDeliveryKind::RegistryFrame => {
                    if immediate.ingress_append_context.is_some() {
                        route_to_connection::deliver_direct_to_full_locally(
                            &immediate, &jid, &stanza,
                        )
                        .await
                    } else {
                        let mut outbound =
                            waddle_xmpp::registry::OutboundStanza::new(stanza.as_ref().clone());
                        outbound.original_receipt_at = received_at;
                        let delivered =
                            immediate
                                .connection_registry
                                .entry(&jid)
                                .is_some_and(|entry| {
                                    immediate.connection_registry.try_send_outbound_if_owner(
                                        &jid,
                                        &entry.binding_id(),
                                        outbound,
                                    ) == waddle_xmpp::registry::BroadcastOutcome::Delivered
                                });
                        if delivered {
                            FullJidDeliveryOutcome::Delivered
                        } else if received_at.is_some() {
                            routing::deliver_to_detached_at(
                                immediate.sm_session_registry,
                                &jid,
                                &stanza,
                                None,
                                received_at,
                            )
                            .await
                            .into()
                        } else {
                            FullJidDeliveryOutcome::Unavailable
                        }
                    }
                }
                PeerDeliveryKind::PeerStanza => {
                    route_to_connection::deliver_peer_to_full_with_registered_remote_at(
                        &immediate,
                        &jid,
                        &stanza,
                        received_at,
                    )
                    .await
                }
                PeerDeliveryKind::DirectFrame => {
                    route_to_connection::deliver_direct_to_full_with_registered_remote_at(
                        &immediate,
                        &jid,
                        &stanza,
                        received_at,
                    )
                    .await
                }
            };
            routing::close_call_setup_from_outcome(call_setup, outcome);
            EffectOutcome::Delivery(outcome)
        }
        ExternalDeliveryEffect::QueueDetached {
            resources,
            stanza,
            call_setup,
            ..
        } => {
            let outcome =
                queue_detached_without_direct_progress(&immediate, resources, &stanza, received_at)
                    .await;
            routing::close_call_setup_from_outcome(call_setup, outcome);
            EffectOutcome::Delivery(outcome)
        }
        ExternalDeliveryEffect::RelayFullJid {
            route_identity: _,
            origin,
            target,
            stanza,
            call_setup,
        } => {
            immediate.ordered_relay_origin = origin;
            let outcome = route_to_connection::deliver_full_jid_via_ordered_relay_at(
                &immediate,
                &target,
                &stanza,
                call_setup.clone(),
                received_at,
            )
            .await;
            EffectOutcome::Delivery(
                finish_full_jid_relay_at(
                    outcome,
                    &immediate,
                    &target,
                    &stanza,
                    call_setup,
                    received_at,
                )
                .await,
            )
        }
        ExternalDeliveryEffect::RelayBareJid {
            origin,
            target,
            stanza,
        } => {
            immediate.ordered_relay_origin = origin;
            EffectOutcome::Delivery(
                route_to_connection::deliver_bare_jid_via_ordered_relay(
                    &immediate, &target, &stanza,
                )
                .await
                .unwrap_or(FullJidDeliveryOutcome::Unavailable),
            )
        }
        ExternalDeliveryEffect::RelayCarbons {
            origin,
            owner,
            exclude,
            message,
            kind,
        } => {
            immediate.ordered_relay_origin = origin;
            super::super::carbons::relay_carbons_only(&immediate, &owner, &message, kind, &exclude)
                .await
                .unwrap_or(EffectOutcome::Unavailable)
        }
        ExternalDeliveryEffect::Carbons {
            owner,
            recipient,
            exclude: _,
            message,
            kind,
        } => EffectOutcome::Delivery(
            super::super::carbons::send_carbon_to_resource(
                &immediate, &owner, &recipient, &message, kind,
            )
            .await,
        ),
        // Ordinary pending delivery and its receipts belong to execute_uow.
        ExternalDeliveryEffect::QueueOfflineDelivery { .. }
        | ExternalDeliveryEffect::NotificationCandidate { .. } => EffectOutcome::Unavailable,
    }
}

/// Non-direct obligations (notably MUC occupant delivery) retain their generic
/// completion path. Direct obligations are intercepted by the ingress arm.
async fn queue_detached_without_direct_progress(
    deps: &Deps<'_>,
    resources: Vec<jid::FullJid>,
    stanza: &waddle_xmpp::Stanza,
    received_at: Option<chrono::DateTime<chrono::Utc>>,
) -> FullJidDeliveryOutcome {
    let mut outcomes = Vec::with_capacity(resources.len());
    for resource in resources {
        let detached_outcomes = route_to_connection::queue_processed_for_detached_at(
            deps,
            vec![resource.clone()],
            &HashSet::new(),
            stanza,
            received_at,
        )
        .await;
        outcomes.push(
            if detached_outcomes.contains(&(
                resource.clone(),
                route_to_connection::DetachedQueueOutcome::Queued,
            )) {
                FullJidDeliveryOutcome::QueuedDetached
            } else {
                route_to_connection::deliver_direct_to_full_with_registered_remote_at(
                    deps,
                    &resource,
                    stanza,
                    received_at,
                )
                .await
            },
        );
    }
    if outcomes.is_empty() {
        FullJidDeliveryOutcome::Unavailable
    } else if outcomes.iter().all(|outcome| {
        matches!(
            outcome,
            FullJidDeliveryOutcome::Delivered | FullJidDeliveryOutcome::QueuedDetached
        )
    }) {
        if outcomes.contains(&FullJidDeliveryOutcome::QueuedDetached) {
            FullJidDeliveryOutcome::QueuedDetached
        } else {
            FullJidDeliveryOutcome::Delivered
        }
    } else {
        FullJidDeliveryOutcome::Dropped
    }
}

/// A handled relay owns its ticket, even when delivery was dropped or uncertain.
#[cfg(test)]
async fn finish_full_jid_relay(
    outcome: Option<FullJidDeliveryOutcome>,
    deps: &Deps<'_>,
    target: &jid::FullJid,
    stanza: &waddle_xmpp::Stanza,
    call_setup: Option<waddle_xmpp::telemetry::call::PendingCallSetupRoute>,
) -> FullJidDeliveryOutcome {
    finish_full_jid_relay_at(outcome, deps, target, stanza, call_setup, None).await
}

async fn finish_full_jid_relay_at(
    outcome: Option<FullJidDeliveryOutcome>,
    deps: &Deps<'_>,
    target: &jid::FullJid,
    stanza: &waddle_xmpp::Stanza,
    call_setup: Option<waddle_xmpp::telemetry::call::PendingCallSetupRoute>,
    received_at: Option<chrono::DateTime<chrono::Utc>>,
) -> FullJidDeliveryOutcome {
    if let Some(outcome) = outcome {
        return outcome;
    }
    let outcome = route_to_connection::deliver_peer_to_full_with_registered_remote_at(
        deps,
        target,
        stanza,
        received_at,
    )
    .await;
    routing::close_call_setup_from_outcome(call_setup, outcome);
    outcome
}

#[cfg(test)]
#[path = "delivery_immediate_tests.rs"]
mod tests;
