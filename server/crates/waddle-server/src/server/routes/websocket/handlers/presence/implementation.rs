//! Implementation behind the parent module facade.

use super::handle_presence_probe;
use super::handle_regular_presence_update;
use super::muc_update;
use super::subscription;

#[cfg(feature = "clustering")]
use super::BareJid;
use super::ConnectionPhase;
use super::Element;
use super::Jid;
#[cfg(feature = "clustering")]
use super::MucProxyOrigin;
use super::NotificationPresenceShow;
#[cfg(feature = "clustering")]
use super::OrderedRelayMucProxyKind;
#[cfg(feature = "clustering")]
use super::OrderedRelayMucProxyOutcome;
use super::OrderedRelayRouteOrigin;
use super::Session;
use super::Stanza;
use super::NS_DELAY;
use super::{
    build_subscription_presence, parse_subscription_presence, PresenceAction, SubscriptionType,
};
use super::{debug, warn};
use super::{
    handle_directed_presence, handle_subscription_presence, try_handle_remote_subscription_presence,
};
use super::{handle_muc_join_with_ordered_relay, handle_muc_leave, MucJoinRequest};
use super::{stanza_to_xml, WebSocketState};
use super::{DefinedCondition, ErrorType, StanzaError};

pub async fn handle_presence_with_ordered_relay(
    presence: xmpp_parsers::presence::Presence,
    context: PresenceHandlerContext<'_>,
) -> Vec<String> {
    handle_presence_impl(presence, context).await
}

pub struct PresenceHandlerContext<'a> {
    pub domain: &'a str,
    pub muc_domain: &'a str,
    /// The tenant the connection acts for, pinned at its upgrade.
    pub tenant: &'a crate::server::routes::websocket::tenancy::TenantContext,
    pub state: &'a WebSocketState,
    pub phase: &'a ConnectionPhase,
    pub authenticated_session: Option<&'a Session>,
    pub occupancy_session: &'a waddle_xmpp_core::OccupancySessionGeneration,
    pub registry_owner: Option<&'a waddle_xmpp::registry::LocalConnectionBindingId>,
    pub ordered_relay_origin: Option<OrderedRelayRouteOrigin>,
}

#[cfg(feature = "clustering")]
pub(crate) async fn handle_ordered_relay_presence_request(
    state: &WebSocketState,
    target: &BareJid,
    presence: xmpp_parsers::presence::Presence,
    ordered_relay_origin: OrderedRelayRouteOrigin,
) -> Result<(), ()> {
    let Some(from) = presence.from.as_ref().map(|from| from.to_bare()) else {
        warn!(
            target = %target,
            "ordered relay presence request missing authoritative from"
        );
        return Err(());
    };
    match parse_subscription_presence(&presence, &from) {
        Ok(PresenceAction::Subscription(request)) => {
            if &request.to != target {
                warn!(
                    target = %target,
                    request_to = %request.to,
                    "ordered relay subscription request target mismatch"
                );
                return Err(());
            }
            handle_subscription_presence(state, request, Some(&ordered_relay_origin)).await;
            Ok(())
        }
        Ok(PresenceAction::Probe {
            from,
            to,
            to_was_full,
        }) => {
            if &to != target {
                warn!(
                    target = %target,
                    probe_to = %to,
                    "ordered relay presence probe target mismatch"
                );
                return Err(());
            }
            let from_full = presence
                .from
                .as_ref()
                .and_then(|jid| jid.clone().try_into_full().ok());
            let suppress_unavailable = from_full.is_some();
            let to_full = if to_was_full {
                presence
                    .to
                    .as_ref()
                    .and_then(|jid| jid.clone().try_into_full().ok())
            } else {
                None
            };
            handle_presence_probe(
                state,
                from,
                from_full,
                to,
                to_full,
                suppress_unavailable,
                Some(&ordered_relay_origin),
            )
            .await;
            Ok(())
        }
        Ok(PresenceAction::PresenceUpdate(_)) => {
            warn!(
                target = %target,
                "ordered relay presence request carried a non-request presence update"
            );
            Err(())
        }
        Ok(_) => Err(()),
        Err(error) => {
            warn!(
                target = %target,
                error = %error,
                "failed to parse ordered relay presence request"
            );
            Err(())
        }
    }
}

pub(in crate::server::routes::websocket::handlers::presence) async fn handle_presence_impl(
    mut presence: xmpp_parsers::presence::Presence,
    context: PresenceHandlerContext<'_>,
) -> Vec<String> {
    strip_client_authored_delay(&mut presence);
    if presence
        .to
        .as_ref()
        .is_none_or(|jid| jid.domain().as_str() != context.muc_domain)
    {
        strip_client_authored_room_payloads(&mut presence);
    }
    // RFC 6120 §10.4: presence for a domain this deployment does not serve,
    // a subscription request or response included, goes to the remote route
    // before any roster, subscription or room handling sees it.
    if let Some(sender) = context.phase.bound_jid() {
        // A room of another tenant of this process is reached as a remote
        // room: through that tenant's room host, as its remote occupant.
        if let Some(target) = crate::server::routes::websocket::co_hosted_rooms::co_hosted_target(
            context.state,
            sender,
            presence.to.as_ref(),
        ) {
            return crate::server::routes::websocket::co_hosted_rooms::offer(
                context.state,
                sender,
                *context.occupancy_session,
                target,
                Stanza::Presence(presence),
            )
            .await
            .iter()
            .map(stanza_to_xml)
            .collect();
        }
        if let Some(destination) =
            crate::server::routes::websocket::handlers::unserved_route::unserved_destination(
                presence.to.as_ref(),
                context.tenant,
                context.state,
            )
        {
            return crate::server::routes::websocket::handlers::unserved_route::route_unserved_presence(
                presence,
                destination,
                sender,
                context.state,
            )
            .await;
        }
    }
    let is_unavailable = presence.type_ == xmpp_parsers::presence::Type::Unavailable;

    // Check if this is a MUC presence (to room@muc.domain/nick)
    if let Some(to_jid) = presence
        .to
        .as_ref()
        .filter(|jid| jid.domain().as_str() == context.muc_domain)
    {
        let room_jid = to_jid.to_bare();
        let Some(nick) = to_jid.resource().map(|resource| resource.as_str()) else {
            warn!(room = %room_jid, "MUC presence missing occupant nick");
            return vec![];
        };

        let Some(sender_jid) = context.phase.bound_jid() else {
            warn!("MUC presence without authenticated session");
            return vec![];
        };

        if is_unavailable {
            // With the mailbox carrying room traffic, a leave from a room
            // another node owns is a room request; the relay is not used.
            #[cfg(feature = "clustering")]
            {
                let mut leave = presence.clone();
                leave.from = Some(jid::Jid::from(sender_jid.clone()));
                leave.to = Some(to_jid.clone());
                if let super::room_request::RoomRequestRoute::Answered(replies) =
                    super::room_request::route_presence_request(
                        context.state,
                        context.authenticated_session,
                        waddle_xmpp::ingress::mailbox::RoomRequestKind::Leave,
                        &room_jid,
                        sender_jid,
                        *context.occupancy_session,
                        Stanza::Presence(leave),
                    )
                    .await
                {
                    crate::server::routes::interpret::record_presence_unavailable_activity_on_state(
                        context.state,
                        &sender_jid.to_bare(),
                        &room_jid,
                    )
                    .await;
                    if !super::room_request::presence_request_refused(&replies) {
                        context
                            .state
                            .deps
                            .protocol
                            .remote_muc_memberships
                            .record_leave_if_session(
                                sender_jid,
                                &room_jid,
                                *context.occupancy_session,
                            );
                    }
                    return replies.iter().map(stanza_to_xml).collect();
                }
            }
            return handle_muc_leave(
                context.state,
                &room_jid,
                sender_jid,
                nick,
                *context.occupancy_session,
                context.ordered_relay_origin.as_ref(),
            )
            .await;
        }

        if presence.type_ != xmpp_parsers::presence::Type::None {
            warn!(
                room = %room_jid,
                nick,
                presence_type = ?presence.type_,
                "Dropping typed MUC presence that is neither available nor unavailable"
            );
            return vec![];
        }

        // XEP-0045 §5.1.3 / §7.7: an in-room presence update from an
        // existing occupant is reflected to all occupants — not
        // re-routed as a fresh join. The dispatcher's prior behavior
        // (always route non-unavailable MUC presence to
        // `handle_muc_join`) silently dropped extension payloads like
        // `<call xmlns='urn:waddle:muc-call:0'/>` because the join's
        // server-built presence template doesn't carry them. Try the
        // update path first; fall through to join if the sender isn't
        // an occupant yet (then the join handler is the correct path
        // and the very next presence update will land here).
        if let Some(replies) = muc_update::try_handle_muc_presence_update(
            context.state,
            &room_jid,
            sender_jid,
            nick,
            *context.occupancy_session,
            &presence,
            muc_update::PresenceNickAuthority::LocalAccount,
        )
        .await
        {
            return replies;
        }

        #[cfg(feature = "clustering")]
        if !muc_update::is_plain_muc_join_presence(&presence) {
            if let Some(origin) = context.ordered_relay_origin.as_ref() {
                if let Some(addressing) =
                    context.state.deps.app_state.clustering_claims.addressing()
                {
                    let mut routed_presence = presence.clone();
                    routed_presence.from = Some(jid::Jid::from(sender_jid.clone()));
                    routed_presence.to = Some(to_jid.clone());
                    let stanza = Stanza::Presence(routed_presence);
                    // With the mailbox carrying room traffic, the update is
                    // a room request; the relay is not used for it.
                    if let super::room_request::RoomRequestRoute::Answered(replies) =
                        super::room_request::route_presence_request(
                            context.state,
                            context.authenticated_session,
                            waddle_xmpp::ingress::mailbox::RoomRequestKind::Presence,
                            &room_jid,
                            sender_jid,
                            *context.occupancy_session,
                            stanza.clone(),
                        )
                        .await
                    {
                        return replies.iter().map(stanza_to_xml).collect();
                    }
                    match addressing.room(&room_jid).command_if_remote(crate::clustering::addressing::RoomCommand { stanza: &stanza, kind: OrderedRelayMucProxyKind::OccupantPresence, sender: MucProxyOrigin::Connection(
                                *context.occupancy_session,
                            ), origin, admission: None })
                        .await
                    {
                        Some(
                            crate::clustering::route_bridge::OrderedRelayMucProxyOutcome::Delivered(
                                replies,
                            ),
                        ) => {
                            // This legacy XML return type loses the association;
                            // the counted frame re-enters the SM queue as Unknown.
                            return replies
                                .into_iter()
                                .map(|reply| stanza_to_xml(&reply.stanza))
                                .collect();
                        }
                        Some(
                            crate::clustering::route_bridge::OrderedRelayMucProxyOutcome::PendingFrames { .. },
                        )
                        | Some(
                            OrderedRelayMucProxyOutcome::MaybeCommitted,
                        )
                        | Some(
                            OrderedRelayMucProxyOutcome::JoinMaybeCommitted,
                        ) => return Vec::new(),
                        Some(OrderedRelayMucProxyOutcome::Unavailable)
                        | Some(OrderedRelayMucProxyOutcome::Dropped)
                        | None => {}
                    }
                }
            }
        }

        // A connection that no longer owns its registry slot has been
        // superseded by a same-FullJID replacement: its (possibly late) join
        // must not be installed over the replacement's occupancy — locally
        // or, for a remotely owned room, at the destination (#1703).
        if let Some(owner) = context.registry_owner {
            if !context
                .state
                .deps
                .protocol
                .connection_registry
                .is_owned_by(sender_jid, owner)
            {
                debug!(
                    room = %room_jid,
                    sender = %sender_jid,
                    "ignored MUC join from a superseded connection"
                );
                return Vec::new();
            }
        }
        let presence_show = presence
            .show
            .clone()
            .map(NotificationPresenceShow::from_xep0045);
        return handle_muc_join_with_ordered_relay(
            context.state,
            MucJoinRequest {
                domain: context.domain,
                room_jid: &room_jid,
                sender_jid,
                nick,
                presence_show,
                authenticated_session: context.authenticated_session,
                occupancy_session: *context.occupancy_session,
                registry_owner: context.registry_owner,
                ordered_relay_origin: context.ordered_relay_origin,
                evidence: crate::permissions::host_grant::PrincipalEvidence::NoStream,
                owned_state: None,
            },
        )
        .await;
    }

    let Some(sender_jid) = context.phase.bound_jid() else {
        warn!("Presence received without authenticated session");
        return vec![];
    };

    if is_directed_presence_update(&presence) {
        handle_directed_presence(
            context.state,
            sender_jid,
            presence,
            context.ordered_relay_origin.as_ref(),
        )
        .await;
        return vec![];
    }

    match parse_subscription_presence(&presence, &sender_jid.to_bare()) {
        Ok(PresenceAction::Subscription(request)) => {
            // A roster contact is an existing local account. Anything else (a
            // bot, a room, an unknown name) declines a request, ignores the
            // rest, and never reaches a roster, the pending queue or another
            // node (RFC 6121 §8.5.1).
            match crate::auth::local_account_jid_exists(
                context.state.deps.app_state.db_pool.global_actor(),
                &request.to,
                request.from.domain().as_str(),
            )
            .await
            {
                Ok(true) => {}
                Ok(false) if request.subscription_type == SubscriptionType::Subscribe => {
                    return vec![stanza_to_xml(&Stanza::Presence(
                        build_subscription_presence(
                            SubscriptionType::Unsubscribed,
                            &request.to,
                            &request.from,
                            None,
                            &[],
                        ),
                    ))];
                }
                Ok(false) => return vec![],
                Err(error) => {
                    warn!(
                        error = %error,
                        to = %request.to,
                        "subscription contact lookup failed"
                    );
                    if request.subscription_type != SubscriptionType::Subscribe {
                        return vec![];
                    }
                    // RFC 6120 §8.3: the request is answered, retryably.
                    let mut reply =
                        xmpp_parsers::presence::Presence::new(xmpp_parsers::presence::Type::Error);
                    reply.id = presence.id.clone();
                    reply.from = Some(Jid::from(request.to.clone()));
                    reply.to = Some(Jid::from(sender_jid.clone()));
                    reply.payloads.push(Element::from(StanzaError::new(
                        ErrorType::Wait,
                        DefinedCondition::InternalServerError,
                        "en",
                        "Contact lookup failed; retry later.",
                    )));
                    return vec![stanza_to_xml(&Stanza::Presence(reply))];
                }
            }
            if try_handle_remote_subscription_presence(
                context.state,
                &request,
                context.ordered_relay_origin.as_ref(),
            )
            .await
            {
                return vec![];
            }
            handle_subscription_presence(
                context.state,
                request,
                context.ordered_relay_origin.as_ref(),
            )
            .await;
        }
        Ok(PresenceAction::Probe {
            from,
            to,
            to_was_full,
        }) => {
            let to_full = if to_was_full {
                presence
                    .to
                    .as_ref()
                    .and_then(|jid| jid.clone().try_into_full().ok())
            } else {
                None
            };
            let mut probe =
                xmpp_parsers::presence::Presence::new(xmpp_parsers::presence::Type::Probe);
            probe.from = Some(Jid::from(from.clone()));
            probe.to = Some(match to_full.as_ref() {
                Some(full) => Jid::from(full.clone()),
                None => Jid::from(to.clone()),
            });
            let stanza = Stanza::Presence(probe);
            if subscription::try_route_presence_to_bare_remote(
                context.state,
                &to,
                &stanza,
                context.ordered_relay_origin.as_ref(),
            )
            .await
            {
                return vec![];
            }
            handle_presence_probe(
                context.state,
                from,
                None,
                to,
                to_full,
                false,
                context.ordered_relay_origin.as_ref(),
            )
            .await;
        }
        Ok(PresenceAction::PresenceUpdate(presence_update)) => {
            handle_regular_presence_update(
                context.state,
                sender_jid,
                context.registry_owner,
                presence_update,
                context.ordered_relay_origin.as_ref(),
            )
            .await;
        }
        Ok(_) => {}
        Err(error) => {
            warn!(error = %error, "Invalid presence stanza");
        }
    }
    vec![]
}

pub(in crate::server::routes::websocket::handlers::presence) fn strip_client_authored_delay(
    presence: &mut xmpp_parsers::presence::Presence,
) {
    presence
        .payloads
        .retain(|payload| !(payload.name() == "delay" && payload.ns() == NS_DELAY));
}

/// Room occupant identity (muc#user) and XEP-0317 hats are authored only by
/// the room service. A person's broadcast or directed presence carrying them
/// would let the recipient mistake it for room presence, e.g. a forged Bot hat.
pub(in crate::server::routes::websocket::handlers::presence) fn strip_client_authored_room_payloads(
    presence: &mut xmpp_parsers::presence::Presence,
) {
    waddle_xmpp::xep::xep0317::strip_hats(presence);
    presence
        .payloads
        .retain(|payload| !payload.is("x", waddle_xmpp::muc::presence::NS_MUC_USER));
}

pub(in crate::server::routes::websocket::handlers::presence) fn is_directed_presence_update(
    presence: &xmpp_parsers::presence::Presence,
) -> bool {
    presence.to.is_some()
        && !matches!(
            presence.type_,
            xmpp_parsers::presence::Type::Subscribe
                | xmpp_parsers::presence::Type::Subscribed
                | xmpp_parsers::presence::Type::Unsubscribe
                | xmpp_parsers::presence::Type::Unsubscribed
                | xmpp_parsers::presence::Type::Probe
        )
}
