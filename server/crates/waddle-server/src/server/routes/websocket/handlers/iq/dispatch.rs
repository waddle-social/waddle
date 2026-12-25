//! Implementation behind the parent module facade.

use super::build_iq_error_xml_typed;
use super::handle_archive_inbox_upload_iq;
use super::handle_blocking_iq;
use super::handle_disco_info_iq;
use super::handle_disco_items_iq;
use super::handle_last_activity_iq;
use super::handle_muc_admin_iq;
use super::handle_muc_owner_and_moderation_iq;
use super::handle_muc_self_ping_iq;
use super::handle_pubsub_iq;
use super::handle_push_iq;
use super::handle_roster_iq;
use super::handle_sans_io_iq;
use super::is_muc_admin_iq;

use super::handle_client_access_iq;
use super::route_full_jid_iq;
use super::stanza_to_xml;
use super::warn;
use super::ConnectionPhase;
use super::IqConnState;
use super::ResolvedPrincipal;
use super::ResponseBatch;
use super::Session;
use super::WebSocketState;
use super::ROSTER_NS;
use super::{
    bad_request_iq_error, forbidden_iq_error, internal_server_error_iq_error,
    item_not_found_iq_error, service_unavailable_iq_error,
};
use super::{
    classify_iq_destination, refuse_unbound_unserved_request, route_iq_response,
    route_unserved_request, unclassified_iq,
};
use super::{handle_call_token_refresh_iq, is_call_token_refresh_iq};
use super::{handle_channel_search_iq, handle_user_search_iq};
use super::{handle_command_iq, other_tenant_admin_command_target, CommandTargets};
use super::{handle_link_preview_lookup_iq, is_link_preview_lookup_iq};
use super::{handle_pin_query_iq, is_pin_query_iq};
use super::{handle_private_storage_iq, handle_vcard_iq};
use super::{is_last_activity_query, is_search_request};
use super::{is_push_disable, is_push_enable};
use super::{StanzaErrorCondition, XmppError};
use crate::destination::{canonical_address, Destination, ServedService};
use crate::server::routes::websocket::frame::ResponseFrame;

pub(in crate::server::routes::websocket::handlers) fn response_batch_from_inline_room_effect_frames(
    frames: crate::room_effect_outbox::drain::InlineRoomEffectDrain,
) -> ResponseBatch {
    let mut batch = ResponseBatch::default();
    for frame in frames.frames {
        batch.push_completion_frame(frame.stanza, frame.completion);
    }
    batch
}

pub(in crate::server::routes::websocket::handlers::iq) fn push_service_stanza_error(
    error: XmppError,
) -> xmpp_parsers::stanza_error::StanzaError {
    match error {
        XmppError::Stanza {
            condition: StanzaErrorCondition::BadRequest,
            ..
        } => bad_request_iq_error("Malformed Push Service request."),
        XmppError::Stanza {
            condition: StanzaErrorCondition::ItemNotFound,
            ..
        } => item_not_found_iq_error("Requested Push Service item not found."),
        XmppError::Stanza {
            condition: StanzaErrorCondition::Forbidden,
            ..
        }
        | XmppError::PermissionDenied(_) => forbidden_iq_error("Push Service request forbidden."),
        _ => internal_server_error_iq_error("Internal server error."),
    }
}

#[derive(Clone, Copy)]
pub(in crate::server::routes::websocket::handlers) struct IqHandlerContext<'a> {
    pub(in crate::server::routes::websocket::handlers) iq: &'a xmpp_parsers::iq::Iq,
    pub(in crate::server::routes::websocket::handlers) id: &'a str,
    pub(in crate::server::routes::websocket::handlers) payload_ns: &'a str,
    pub(in crate::server::routes::websocket::handlers) target_to: Option<&'a str>,
    pub(in crate::server::routes::websocket::handlers) has_destroy: bool,
    pub(in crate::server::routes::websocket::handlers) domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) muc_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) upload_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) spaces_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) community_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) extensions_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) push_domain: &'a str,
    pub(in crate::server::routes::websocket::handlers) response_from: Option<&'a str>,
    pub(in crate::server::routes::websocket::handlers) response_to: Option<&'a str>,
}

/// XEP-0191 §3.4-3.5 gate for an IQ request to a local account's bare JID,
/// which the server answers on the account's behalf (vCard, disco, PEP,
/// private storage, ...). It runs before any per-namespace handler.
///
/// - The target has blocked the sender: `service-unavailable`.
/// - The sender has blocked the target: `not-acceptable` with `<blocked/>`.
/// - The blocklist cannot be read: `internal-server-error`.
///
/// Requests to the sender's own bare JID are never gated (note 8: a block rule
/// cannot separate a user's own resources). Returns `None` to continue.
async fn local_bare_block_gate(
    iq: &xmpp_parsers::iq::Iq,
    sender: &jid::FullJid,
    target: &jid::BareJid,
    state: &WebSocketState,
) -> Option<Vec<String>> {
    if *target == sender.to_bare() {
        return None;
    }
    let blocking = super::super::tenant_stores::blocking(state, &sender.to_bare());
    let outgoing = blocking
        .is_blocked_jid(&sender.to_bare(), &jid::Jid::from(target.clone()))
        .await;
    let incoming = match outgoing {
        Ok(false) => {
            super::super::tenant_stores::blocking(state, target)
                .is_blocked_jid(target, &jid::Jid::from(sender.clone()))
                .await
        }
        _ => Ok(false),
    };
    let error = |condition| {
        vec![build_iq_error_xml_typed(
            iq.id(),
            Some(target.as_str()),
            Some(sender.as_str()),
            condition,
        )]
    };
    match (outgoing, incoming) {
        (Ok(true), _) => Some(super::outgoing_block_frames(
            iq,
            sender,
            &jid::Jid::from(target.clone()),
        )),
        (Ok(false), Ok(true)) => Some(error(service_unavailable_iq_error(
            "Service unavailable at this address.",
        ))),
        (Ok(false), Ok(false)) => None,
        (Err(e), _) | (_, Err(e)) => {
            warn!(error = %e, target = %target, sender = %sender, "Failed to check blocklist before answering IQ for a local account");
            Some(error(internal_server_error_iq_error(
                "Internal server error.",
            )))
        }
    }
}

pub async fn handle_iq_with_conn_state(
    mut iq: xmpp_parsers::iq::Iq,
    domain: &str,
    muc_domain: &str,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
) -> ResponseBatch {
    // The connection's tenant answers with its own services.
    let tenant_service_domains = conn_state.tenant.services();
    let spaces_domain = tenant_service_domains.spaces.clone();
    let community_domain = tenant_service_domains.community.clone();
    let upload_domain = tenant_service_domains.upload.clone();
    let extensions_domain = tenant_service_domains.extensions.clone();
    let push_domain = tenant_service_domains.push.clone();

    // RFC 7622 §3.2: `node@domain.` and `node@domain` are one address. Every
    // handler below compares `to` with served addresses as text and answers
    // from it, so the stanza carries the canonical form the destination
    // classifier uses; otherwise a trailing dot would make each specific
    // handler miss and leave the request to a fallback answering for a
    // different entity. Replies therefore come from the canonical address.
    if let Some(to) = iq.to_mut() {
        *to = canonical_address(to);
    }

    let id = iq.id().to_string();
    let to = iq.to().map(|jid| jid.to_string());
    let from = iq.from().map(|jid| jid.to_string());
    let response_from = to.as_deref();
    let response_to = from.as_deref();

    // A tenant administered by an account of another tenant of this process
    // answers that administrator's discovery and administration commands,
    // which would otherwise be answered as any other tenant's would be. The
    // handlers decide from the session's authenticated JID whether it
    // administers the tenant; any other sender is answered as a remote
    // server's account is.
    if phase.bound_jid().is_some() {
        if other_tenant_admin_command_target(&iq, state, domain).is_some() {
            return handle_command_iq(
                &iq,
                state,
                CommandTargets {
                    domain,
                    muc_domain,
                    extensions_domain: &extensions_domain,
                    push_domain: &push_domain,
                },
                authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                phase.bound_jid(),
                conn_state.active_inference_sessions.as_deref_mut(),
            )
            .await
            .into();
        }
        if let Some(batch) =
            super::administered_tenant::answer(&iq, state, phase, domain, authenticated_session)
                .await
        {
            return batch;
        }
    }
    // A request for the server domain or a service of another tenant of this
    // process is answered as a remote server's would be, by what answers a
    // remote principal's (`co_hosted`); a result or error for it answers
    // nothing this server asked and is dropped.
    if let Some(sender) = phase.bound_jid() {
        if let Some(target) =
            crate::server::routes::websocket::co_hosted::co_hosted_target(state, sender, iq.to())
        {
            if !matches!(
                &iq,
                xmpp_parsers::iq::Iq::Get { .. } | xmpp_parsers::iq::Iq::Set { .. }
            ) {
                return ResponseBatch::default();
            }
            if let Some(owner) = target.calls_mixer() {
                return super::visitor_calls::answer(
                    iq,
                    sender,
                    owner,
                    state,
                    authenticated_session,
                    phase,
                    conn_state,
                )
                .await;
            }
            if let Some(answers) = super::call_knock::answer(
                &iq,
                Some(sender),
                target.tenant().services().muc.as_str(),
                state,
                true,
            )
            .await
            {
                return answers.into();
            }
            if let Some(answers) =
                super::visitor_host_commands::answer(&iq, sender, target.tenant(), state).await
            {
                return answers.into();
            }
            return crate::server::routes::websocket::co_hosted::offer(
                state,
                sender,
                *conn_state.occupancy_session,
                target,
                waddle_xmpp::Stanza::Iq(Box::new(iq)),
            )
            .await
            .iter()
            .map(stanza_to_xml)
            .collect::<Vec<_>>()
            .into();
        }
    }
    // RFC 6120 §10: classify the destination before any namespace handler can
    // answer for it. Results and errors are routed by address alone, so a
    // peer reply cannot be consumed by a handler or by a server-issued CAPS
    // query whose ID it happens to share.
    let Some(destination) = classify_iq_destination(&iq, conn_state.tenant, state) else {
        return unclassified_iq(&iq, response_from);
    };
    if matches!(
        &iq,
        xmpp_parsers::iq::Iq::Result { .. } | xmpp_parsers::iq::Iq::Error { .. }
    ) {
        return route_iq_response(
            iq,
            destination,
            state,
            phase,
            conn_state.ordered_relay_origin.clone(),
            response_from,
        )
        .await;
    }
    // A request to an unserved domain never reaches a local handler that
    // could fabricate the remote entity's answer, whatever the stream phase.
    // A bound resource's request goes to the remote route; before binding
    // there is no address to stamp as its sender, so it is refused
    // (RFC 6120 §7.1).
    if let Some(unserved) = destination.unserved() {
        return match phase.bound_jid() {
            Some(sender) => route_unserved_request(iq, unserved, sender, state).await,
            None => refuse_unbound_unserved_request(&iq, response_from),
        };
    }

    if let (Destination::LocalBare(target), Some(sender)) = (&destination, phase.bound_jid()) {
        if let Some(frames) = local_bare_block_gate(&iq, sender, target, state).await {
            return frames.into();
        }
    }

    if let Some(answers) =
        super::call_knock::answer(&iq, phase.bound_jid(), muc_domain, state, false).await
    {
        return answers.into();
    }

    let payload_ns = match &iq {
        xmpp_parsers::iq::Iq::Get { payload: e, .. }
        | xmpp_parsers::iq::Iq::Set { payload: e, .. } => e.ns(),
        _ => String::new(),
    };
    if payload_ns == waddle_xmpp::xep::xep0215::NS_EXT_DISCO
        && matches!(
            destination,
            Destination::Service {
                service: ServedService::CallsMixer,
                ..
            }
        )
    {
        let sender = phase.bound_jid();
        if let Some(sender) = sender {
            *iq.from_mut() = Some(sender.clone().into());
        }
        return super::relay_credentials::answer(&iq, sender, conn_state.tenant, state, conn_state)
            .await;
    }
    let has_destroy = match &iq {
        xmpp_parsers::iq::Iq::Set { payload: e, .. } => e
            .get_child("destroy", "http://jabber.org/protocol/muc#owner")
            .is_some(),
        _ => false,
    };

    if waddle_xmpp::xep::xep0410::is_self_ping(&iq)
        && iq.to().is_some_and(|to| to.domain().as_str() == muc_domain)
    {
        return handle_muc_self_ping_iq(&iq, state, phase.bound_jid(), response_from, response_to)
            .await
            .into();
    }

    if is_call_token_refresh_iq(&iq) {
        return handle_call_token_refresh_iq(
            &iq,
            domain,
            state,
            phase.bound_jid(),
            conn_state,
            response_from,
            response_to,
        )
        .await
        .into();
    }

    if is_link_preview_lookup_iq(&iq) {
        return handle_link_preview_lookup_iq(
            &iq,
            phase.bound_jid(),
            state,
            muc_domain,
            response_from,
            response_to,
            state.deps.occupant_id_secret.key(),
        )
        .await
        .into();
    }

    if payload_ns == ROSTER_NS {
        return handle_roster_iq(
            &iq,
            domain,
            state,
            phase.bound_jid(),
            conn_state.roster_interested,
            conn_state.registry_owner,
        )
        .await
        .into();
    }

    // Namespace-based dispatch takes priority over the generic
    // full-jid forwarder ONLY for the handful of namespaces whose
    // server-side handler must mediate the stanza before it reaches
    // the peer — e.g. XEP-0166 Jingle stamping a LiveKit join token
    // onto the Waddle transport in the rewrite path. For other
    // handler-registered namespaces (XEP-0199 ping, XEP-0030
    // disco#info, etc.) a request addressed to another resource is
    // forwarded verbatim and answered by that resource's client, not
    // by a local handler (RFC 6120 §10.5.4). A server-domain resource
    // takes the same route: no client can bind it, so the peer route
    // answers `service-unavailable` (§10.5.2).
    let payload_mediates_peer_routing = matches!(
        payload_ns.as_str(),
        s if s == waddle_xmpp::xep::xep0166::NS_JINGLE
            || s == waddle_xmpp::xep::xep0215::NS_EXT_DISCO
    );
    if !payload_mediates_peer_routing {
        if let Destination::LocalFull(target) | Destination::ServerResource(target) = destination {
            return route_full_jid_iq(
                iq,
                state,
                phase.bound_jid(),
                target,
                response_from,
                conn_state.ordered_relay_origin.clone(),
            )
            .await
            .into();
        }
    }

    let handler_ctx = IqHandlerContext {
        iq: &iq,
        id: id.as_str(),
        payload_ns: payload_ns.as_str(),
        target_to: to.as_deref(),
        has_destroy,
        domain,
        muc_domain,
        upload_domain: upload_domain.as_str(),
        spaces_domain: spaces_domain.as_str(),
        community_domain: community_domain.as_str(),
        extensions_domain: extensions_domain.as_str(),
        push_domain: push_domain.as_str(),
        response_from,
        response_to,
    };

    // `Some(_)` means a registered dispatcher handler owned this IQ;
    // it is terminal even when the frame list is empty (e.g. a Jingle
    // 1:1 stanza forwarded to the peer with no synchronous reply for
    // the sender). Only `None` — no handler claimed the namespace —
    // continues to the remaining branches below.
    if let Some(frames) =
        handle_sans_io_iq(handler_ctx, state, authenticated_session, phase, conn_state).await
    {
        return frames.into();
    }

    // jabber:iq:roster is served by handle_roster_iq above because it needs
    // durable roster storage and roster-push fanout.
    let misc_response = if waddle_xmpp::xep::xep0054::is_vcard_get(&iq)
        || waddle_xmpp::xep::xep0054::is_vcard_set(&iq)
    {
        handle_vcard_iq(&iq, state, phase.bound_jid(), response_from, response_to).await
    } else if waddle_xmpp::xep::xep0494::is_cam_query(&iq) {
        handle_client_access_iq(
            &iq,
            state,
            phase.bound_jid(),
            authenticated_session,
            response_from,
            response_to,
        )
        .await
    } else if is_last_activity_query(&iq) {
        handle_last_activity_iq(
            &iq,
            domain,
            state,
            phase.bound_jid(),
            response_from,
            response_to,
        )
        .await
    } else if waddle_xmpp::xep::xep0049::is_private_storage_query(&iq) {
        handle_private_storage_iq(&iq, state, phase.bound_jid(), response_from, response_to).await
    } else if waddle_xmpp::xep::xep0191::is_blocking_query(&iq) {
        handle_blocking_iq(
            &iq,
            state,
            phase.bound_jid(),
            response_from,
            response_to,
            conn_state,
        )
        .await
    } else if is_push_enable(&iq) || is_push_disable(&iq) {
        handle_push_iq(
            &iq,
            state,
            phase.bound_jid(),
            conn_state.tenant,
            response_from,
            response_to,
        )
        .await
    } else if is_search_request(&iq) {
        handle_channel_search_iq(&iq, muc_domain, state, response_from, response_to).await
    } else if payload_ns == "jabber:iq:search" {
        handle_user_search_iq(&iq, domain, state, response_from, response_to).await
    } else {
        Vec::new()
    };
    if !misc_response.is_empty() {
        return misc_response.into();
    }

    let disco_info_response =
        handle_disco_info_iq(handler_ctx, state, phase, authenticated_session).await;
    if !disco_info_response.is_empty() {
        return super::disco_info::guard_unmanaged_space_info(
            &iq,
            state,
            phase.bound_jid(),
            disco_info_response,
        );
    }

    let disco_items_response = handle_disco_items_iq(handler_ctx, state, phase).await;
    if !disco_items_response.is_empty() {
        return guard_legacy_replies(&iq, state, phase.bound_jid(), disco_items_response);
    }

    if payload_ns == "http://jabber.org/protocol/commands" {
        return handle_command_iq(
            &iq,
            state,
            CommandTargets {
                domain,
                muc_domain,
                extensions_domain: &extensions_domain,
                push_domain: &push_domain,
            },
            authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
            phase.bound_jid(),
            conn_state.active_inference_sessions.as_deref_mut(),
        )
        .await
        .into();
    }

    if payload_ns == "http://jabber.org/protocol/muc#admin" && is_muc_admin_iq(&iq, muc_domain) {
        return handle_muc_admin_iq(
            &iq,
            muc_domain,
            state,
            phase.bound_jid(),
            &crate::permissions::host_grant::PrincipalEvidence::NoStream,
            response_from,
            response_to,
        )
        .await;
    }

    if is_pin_query_iq(&iq, muc_domain, domain) {
        return handle_pin_query_iq(&iq, state, phase.bound_jid(), response_from, response_to)
            .await
            .into();
    }

    let muc_owner_or_moderation =
        handle_muc_owner_and_moderation_iq(handler_ctx, state, phase, authenticated_session).await;
    // An owner destroy can commit and still produce no frames: when the
    // handler cannot deliver the completion itself it leaves the requester
    // without a reply rather than send a result ahead of the destroy
    // presence. That request was handled; it must not fall through to the
    // unknown-IQ error below.
    let owner_destroy = has_destroy && payload_ns == "http://jabber.org/protocol/muc#owner";
    if owner_destroy
        || !muc_owner_or_moderation.frames.is_empty()
        || !muc_owner_or_moderation.completions.is_empty()
    {
        return muc_owner_or_moderation;
    }

    let archive_inbox_upload =
        handle_archive_inbox_upload_iq(&iq, &id, payload_ns.as_str(), domain, state, phase).await;
    if !archive_inbox_upload.is_empty() {
        return archive_inbox_upload.into();
    }

    let pubsub_response = handle_pubsub_iq(handler_ctx, state, phase, authenticated_session).await;
    if !pubsub_response.is_empty() {
        return guard_legacy_replies(&iq, state, phase.bound_jid(), pubsub_response);
    }

    // Unknown IQ namespace - log a compact summary and return an error.
    // RFC 6120 section 8.4 / 10.3.3: a get or set whose payload namespace
    // the entity does not understand MUST be answered with
    // <service-unavailable/>.
    let payload_ns = (!payload_ns.is_empty()).then_some(payload_ns.as_str());
    warn!(id = %id, payload_ns, "Unhandled IQ stanza");
    vec![build_iq_error_xml_typed(
        &id,
        response_from,
        response_to,
        service_unavailable_iq_error("Service unavailable at this address."),
    )]
    .into()
}

/// Fences a Spaces-service reply that names an unmanaged Space node to the
/// resource it answers, so a later replay cannot reach another resource.
fn guard_legacy_replies(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    requester: Option<&jid::FullJid>,
    replies: Vec<String>,
) -> ResponseBatch {
    use crate::server::routes::websocket::resume_replay::{authorize_legacy_reply, LegacyReplay};
    use xmpp_parsers::iq::Iq;

    let Some(tenant) = state.requester_tenant(requester, iq.to()) else {
        return replies.into();
    };
    let service = tenant.services().spaces.as_str();
    if !matches!(iq, Iq::Get { .. }) || iq.to().is_none_or(|to| to.as_str() != service) {
        return replies.into();
    }
    let mut frames = Vec::with_capacity(replies.len());
    for xml in replies {
        match authorize_legacy_reply(xml, requester, service, &state.deps.app_state.host_grants) {
            Some(LegacyReplay::Ordinary(xml)) => frames.push(ResponseFrame::from(xml)),
            Some(LegacyReplay::Fenced(frame)) => frames.push(frame),
            None => {
                return ResponseBatch::from_frames(vec![super::iq_to_xml(Iq::Error {
                    from: iq.to().cloned(),
                    to: requester.map(|jid| jid.clone().into()),
                    id: iq.id().to_owned(),
                    payload: None,
                    error: super::item_not_found_iq_error("Requested item not found."),
                })])
            }
        }
    }
    ResponseBatch::from_frames(frames)
}
