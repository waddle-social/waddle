//! Implementation behind the parent module facade.

use super::handle_presence_probe;
use super::handle_regular_presence_update;
use super::muc_update;
use super::subscription;

use super::ConnectionPhase;
use super::Element;
use super::Jid;
use super::NotificationPresenceShow;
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
        if let Some(target) = crate::server::routes::websocket::co_hosted::co_hosted_target(
            context.state,
            sender,
            presence.to.as_ref(),
        ) {
            return crate::server::routes::websocket::co_hosted::offer(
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
                password: waddle_xmpp::muc::join_presence_password(&presence),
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
                crate::server::routes::websocket::handlers::tenant_stores::db(
                    context.state,
                    &sender_jid.to_bare(),
                )
                .global_actor(),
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
