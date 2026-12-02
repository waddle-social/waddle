//! Implementation behind the parent module facade.

use super::try_route_presence_to_bare_remote;
use super::update_subscription_roster_state;
use super::OrderedRelayRouteOrigin;
use super::{build_subscription_presence, debug, warn, Stanza, SubscriptionType, WebSocketState};
use super::{recipient_blocks_sender, roster_storage};
use super::{
    record_stanza_for_detached_available_resources,
    record_subscription_stanza_for_detached_resources_excluding, send_existing_subscription_ack,
    send_subscription_presence_side_effects, subscription_presence_recipients,
};
use super::{send_current_presence_from_user_to_user, send_unavailable_presence_from_user_to_user};

pub(in crate::server::routes::websocket::handlers::presence) async fn try_handle_remote_subscription_presence(
    _state: &WebSocketState,
    _request: &waddle_xmpp::presence::subscription::PresenceSubscriptionRequest,
    _ordered_relay_origin: Option<&OrderedRelayRouteOrigin>,
) -> bool {
    false
}

pub(in crate::server::routes::websocket::handlers::presence) async fn handle_subscription_presence(
    state: &WebSocketState,
    request: waddle_xmpp::presence::subscription::PresenceSubscriptionRequest,
    ordered_relay_origin: Option<&OrderedRelayRouteOrigin>,
) {
    if recipient_blocks_sender(state, &request.to, &request.from).await {
        debug!(from = %request.from, to = %request.to, "Dropping subscription presence blocked by recipient");
        return;
    }
    if request.subscription_type == SubscriptionType::Unsubscribe {
        state
            .deps
            .protocol
            .connection_registry
            .remove_pending_subscribe(&request.to, &request.from);
    }
    if matches!(
        request.subscription_type,
        SubscriptionType::Subscribed | SubscriptionType::Unsubscribed
    ) {
        state
            .deps
            .protocol
            .connection_registry
            .remove_pending_subscribe(&request.from, &request.to);
    }

    let Some(storage) = roster_storage(state, &request.to).await else {
        return;
    };
    let update = match update_subscription_roster_state(
        state,
        &storage,
        &request,
        ordered_relay_origin,
    )
    .await
    {
        Ok(Some(update)) => update,
        Ok(None) => {
            debug!(from = %request.from, to = %request.to, kind = ?request.subscription_type, "Ignoring invalid subscription transition");
            return;
        }
        Err(error) => {
            warn!(error = %error, from = %request.from, to = %request.to, "Failed to update roster subscription state");
            return;
        }
    };

    // A contact whose presence subscription to a local account ends loses
    // its access to that account's PEP nodes (XEP-0163).
    let access_ended = match request.subscription_type {
        SubscriptionType::Unsubscribe => Some((&request.to, &request.from)),
        SubscriptionType::Unsubscribed => Some((&request.from, &request.to)),
        _ => None,
    };
    if let Some((owner, contact)) = access_ended.filter(|(owner, _)| state.serves(owner)) {
        crate::server::routes::websocket::handlers::pubsub_fanout::revoke_lost_pep_subscriptions(
            state, owner, contact,
        )
        .await;
    }

    // Roster pushes are now emitted inline by `update_subscription_roster_state`
    // (see PR #336 review on cross-user lock deadlock). Only the post-roster
    // presence side effects remain here.
    if update.auto_approve_subscribe {
        send_existing_subscription_ack(
            state,
            &request.to,
            &request.from,
            request.status.as_deref(),
            &request.payloads,
            ordered_relay_origin,
        )
        .await;
        send_current_presence_from_user_to_user(
            state,
            &request.to,
            &request.from,
            ordered_relay_origin,
        )
        .await;
        return;
    }

    if !update.forward_subscription_stanza {
        return;
    }

    let stanza = Stanza::Presence(build_subscription_presence(
        request.subscription_type,
        &request.from,
        &request.to,
        request.status.as_deref(),
        &request.payloads,
    ));
    if request.subscription_type == SubscriptionType::Subscribe {
        state
            .deps
            .protocol
            .connection_registry
            .queue_pending_subscription_stanza(&request.to, stanza.clone());
    }
    if request.subscription_type == SubscriptionType::Unsubscribed
        && update.send_unavailable_before_unsubscribed
    {
        send_unavailable_presence_from_user_to_user(
            state,
            &request.from,
            &request.to,
            ordered_relay_origin,
        )
        .await;
    }

    let routed_remote_after_local_update = request.subscription_type
        == SubscriptionType::Subscribed
        && try_route_presence_to_bare_remote(state, &request.to, &stanza, ordered_relay_origin)
            .await;

    if !routed_remote_after_local_update {
        let resources = subscription_presence_recipients(state, &request).await;
        let mut delivered = 0usize;
        let mut delivered_resources = Vec::new();
        if resources.is_empty() && request.subscription_type == SubscriptionType::Subscribe {
            let _recorded = record_stanza_for_detached_available_resources(
                state,
                &request.to,
                &stanza,
                "subscription presence",
            )
            .await;
            state
                .deps
                .protocol
                .connection_registry
                .queue_pending_subscription_stanza(&request.to, stanza);
        } else {
            for resource in &resources {
                if state
                    .deps
                    .protocol
                    .connection_registry
                    .send_to(resource, stanza.clone())
                    .await
                    .is_sent()
                {
                    delivered += 1;
                    delivered_resources.push(resource.clone());
                }
            }
            delivered += record_subscription_stanza_for_detached_resources_excluding(
                state,
                &request,
                &stanza,
                &delivered_resources,
            )
            .await;
            if delivered == 0 && request.subscription_type == SubscriptionType::Subscribe {
                state
                    .deps
                    .protocol
                    .connection_registry
                    .queue_pending_subscription_stanza(&request.to, stanza);
            }
        }
    }

    send_subscription_presence_side_effects(state, &request, ordered_relay_origin).await;
}
