use super::pubsub_admin::handle_pubsub_admin_request;
use super::{
    build_iq_error_xml_typed, build_pubsub_error, build_pubsub_items_result,
    build_pubsub_publish_result, build_pubsub_success, debug, handle_community_items,
    handle_community_publish, handle_community_retract, handle_extension_route_items,
    handle_spaces_items, handle_spaces_publish, handle_spaces_retract, iq_to_xml,
    is_pep_self_or_to, is_pubsub_iq, not_allowed_iq_error, not_authorized_iq_error,
    parse_pubsub_iq, stanza_to_xml, warn, BareJid, ConnectionPhase, Element, IqHandlerContext, Jid,
    PubSubError, PubSubItemsRead, PubSubRequest, Session, Stanza, WebSocketState,
};
use crate::profile::owned_fields::reconcile_client_vcard4;
use crate::profile::{acquire_profile_lock, ProviderOwnedField};
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::ResolvedPrincipal;
use waddle_xmpp::xep::xep0084::{NODE_AVATAR_DATA, NODE_AVATAR_METADATA};
use waddle_xmpp::xep::xep0292::{is_vcard4_element, PEP_NODE_VCARD4};

/// `<text/>` for refusing a client's removal of its own vCard4 node or
/// item, which carries the identity-provider-owned name and picture.
const VCARD4_REMOVAL_REFUSAL: &str =
    "Your profile card carries the name and picture from your sign-in provider and cannot be removed.";

pub(super) async fn handle_pubsub_iq(
    ctx: IqHandlerContext<'_>,
    state: &WebSocketState,
    phase: &ConnectionPhase,
    authenticated_session: Option<&Session>,
) -> Vec<String> {
    let iq = ctx.iq;
    let id = ctx.id;
    let muc_domain = ctx.muc_domain;
    let spaces_domain = ctx.spaces_domain;
    let community_domain = ctx.community_domain;
    let extensions_domain = ctx.extensions_domain;
    let push_domain = ctx.push_domain;
    let response_from = ctx.response_from;
    let response_to = ctx.response_to;

    // PubSub / PEP (XEP-0060, XEP-0163)
    if is_pubsub_iq(iq) {
        if !phase.is_ready() {
            return vec![build_iq_error_xml_typed(
                id,
                response_from,
                response_to,
                not_authorized_iq_error("Authentication required."),
            )];
        }

        let Some(user_jid) = phase.bound_jid().map(|jid| jid.to_bare()) else {
            return vec![build_iq_error_xml_typed(
                id,
                response_from,
                response_to,
                not_authorized_iq_error("Authentication required."),
            )];
        };

        let target_jid = match iq.to() {
            Some(to_jid) => to_jid.to_bare(),
            None => user_jid.clone(),
        };

        let request = match parse_pubsub_iq(iq) {
            Ok(req) => req,
            Err(error) => {
                warn!(?error, "Failed to parse PubSub request");
                return vec![iq_to_xml(build_pubsub_error(iq, error))];
            }
        };

        // Event workspaces live under room JIDs, never under the public
        // community calendar or personal PEP service. Intercept every room
        // PubSub operation, including owner/configuration requests, so generic
        // node ACLs cannot bypass the room's current membership boundary.
        if target_jid.node().is_some() && target_jid.domain().as_str() == muc_domain {
            let Some(sender) = phase.bound_jid() else {
                return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
            };
            return super::event_planning::handle_room_pubsub(
                iq,
                state,
                &target_jid,
                sender,
                request,
            )
            .await;
        }

        debug!(?request, "Handling PubSub request via WebSocket");

        // Enrolled Spaces use the host-grant authority. Do not fall
        // through to the generic PubSub stores for one of these nodes.
        if target_jid.as_str() == spaces_domain {
            let enrolled = match enrolled_scope_guarded_node(&request) {
                Ok(Some(node)) => {
                    state
                        .deps
                        .app_state
                        .host_grants
                        .space_enrolled_at(&target_jid, node)
                        .await
                }
                Ok(None) => Ok(false),
                Err(()) => Ok(true),
            };
            if enrolled != Ok(false) {
                let response = match (enrolled, request) {
                    (
                        Ok(true),
                        request @ (PubSubRequest::Publish { .. } | PubSubRequest::Retract { .. }),
                    ) => {
                        super::protected_space_bookmarks::write(
                            iq,
                            state,
                            &target_jid,
                            &user_jid,
                            authenticated_session,
                            request,
                        )
                        .await
                    }
                    _ => build_pubsub_error(iq, PubSubError::Forbidden),
                };
                return vec![iq_to_xml(response)];
            }
        }

        // The identity provider owns the account's name and picture
        // (`crate::profile::owned_fields`). The server's own OIDC
        // sync writes the PEP nodes through storage, never through
        // this handler, so the refusal only meets client stanzas.
        if target_jid == user_jid {
            if let Some(text) = provider_owned_node_refusal(&request) {
                return vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    not_allowed_iq_error(text),
                )];
            }
        }

        match request {
            PubSubRequest::Publish {
                node,
                item,
                publish_options,
            } => {
                if !matches!(iq, xmpp_parsers::iq::Iq::Set { .. }) {
                    return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::BadRequest))];
                }
                // XEP-0060 §7.1.5: every publish-options field is a
                // precondition, and an unknown field rejects the publish.
                let preconditions = match publish_options
                    .as_deref()
                    .map(waddle_xmpp_core::pubsub::parse_publish_options_form)
                    .transpose()
                {
                    Ok(preconditions) => preconditions,
                    Err(error) => {
                        debug!(%error, "Rejecting malformed publish-options");
                        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::BadRequest))];
                    }
                };
                // Only the PEP / generic node store enforces publish-options;
                // the Waddle-specific Spaces and Community services do not
                // support them and say so rather than ignoring a precondition.
                if preconditions.is_some()
                    && (target_jid.to_string() == spaces_domain
                        || target_jid.to_string() == community_domain)
                {
                    return vec![iq_to_xml(build_pubsub_error(
                        iq,
                        PubSubError::UnsupportedFeature(
                            waddle_xmpp_core::pubsub::stanzas::PubSubUnsupportedFeature::PublishOptions,
                        ),
                    ))];
                }
                // A room-bound extension node is written by the room's
                // current right, not by an affiliation an earlier read left.
                if super::extension_route_room_access(
                    state,
                    &target_jid,
                    &node,
                    &user_jid,
                    crate::permissions::Permission::SendMessage,
                )
                .await
                    == super::ExtensionRouteAccess::Denied
                {
                    return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
                }

                if target_jid.to_string() == spaces_domain {
                    return handle_spaces_publish(
                        iq,
                        state,
                        muc_domain,
                        spaces_domain,
                        &node,
                        item,
                        authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                    )
                    .await
                    .into_iter()
                    .map(iq_to_xml)
                    .collect();
                }
                if target_jid.to_string() == community_domain {
                    return handle_community_publish(
                        iq,
                        state,
                        community_domain,
                        &node,
                        item,
                        authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                    )
                    .await;
                }

                if target_jid.to_string() == push_domain {
                    // XEP-0357 publishes to a Push Service are emitted by the
                    // user's XMPP server, not by arbitrary client full JIDs.
                    // Durable server-origin publish jobs enter through the
                    // internal XEP-0060 PubSub IQ path; client WebSocket
                    // ingress is forbidden.
                    return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
                }

                if super::story_attachments::is_story_attachment_node(&node, &target_jid) {
                    return super::story_attachments::handle_story_attachment_publish(
                        iq,
                        state,
                        &target_jid,
                        &node,
                        item,
                        authenticated_session,
                    )
                    .await;
                }
                if super::story_attachments::is_story_attachment_summary_node(&node) {
                    // The service maintains summary nodes; no entity writes them.
                    return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
                }

                let is_pep = is_pep_self_or_to(iq, &target_jid, &user_jid);
                match crate::pubsub_authz::can_publish(
                    &state.deps.protocol.pubsub_storage,
                    &target_jid,
                    &node,
                    &user_jid,
                    is_pep,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        // For PEP, before the node exists, can_publish returns false because
                        // get_node returns None. Allow PEP auto-create when the publisher is
                        // the PEP owner (target == user) — this is the standard PEP semantics.
                        if is_pep && target_jid == user_jid {
                            // PEP self-publish: fall through to auto-create path.
                        } else {
                            // For non-PEP nodes, distinguish missing node (NodeNotFound,
                            // XEP-0060 §7.1) from an existing node with access denied (Forbidden).
                            let node_exists = state
                                .deps
                                .protocol
                                .pubsub_storage
                                .get_node(&target_jid, &node)
                                .await
                                .ok()
                                .flatten()
                                .is_some();
                            let error = if node_exists {
                                build_pubsub_error(iq, PubSubError::Forbidden)
                            } else {
                                build_pubsub_error(iq, PubSubError::NodeNotFound)
                            };
                            return vec![iq_to_xml(error)];
                        }
                    }
                    Err(e) => {
                        warn!("PubSub publish authz check failed: {e}");
                        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
                    }
                }

                // A publish to the account's own vCard4 node keeps the
                // identity-provider-owned `fn` / `photo`: it is refused
                // if it would change them, and the stored values are
                // carried over if it omits them. The profile lock keeps
                // the OIDC chain's read-modify-write of the same item
                // from interleaving with this one.
                let own_vcard4 = is_pep && target_jid == user_jid && node == PEP_NODE_VCARD4;
                let _profile_guard = if own_vcard4 {
                    Some(acquire_profile_lock(state, &user_jid).await)
                } else {
                    None
                };
                let item = if own_vcard4 {
                    let response_addr = (response_from, response_to);
                    match reconcile_own_vcard4_publish(iq, response_addr, state, &user_jid, item)
                        .await
                    {
                        Ok(item) => item,
                        Err(response) => return vec![response],
                    }
                } else {
                    item
                };

                if is_pep && node == waddle_xmpp::xep::xep0402::PEP_NODE {
                    if let Err(error) = validate_xep0402_bookmark_publish_request(&item) {
                        return vec![iq_to_xml(build_pubsub_error(iq, error))];
                    }
                }

                // XEP-0501: every item of a stories node carries exactly one
                // enclosure. The service binds the story to its author.
                let item = if is_pep && node == waddle_xmpp_core::xep0501::PUBSUB_NODE_STORIES {
                    match stamp_story_publish(item, &user_jid) {
                        Ok(item) => item,
                        Err(error) => return vec![iq_to_xml(build_pubsub_error(iq, error))],
                    }
                } else {
                    item
                };

                // Pre-publish reconcile for well-known PEP nodes whose
                // canonical XEP-defined config differs from the
                // generic `pep_default()`. Only the owner's own PEP
                // service is affected — peer fetches go through the
                // Items arm, not Publish.
                if is_pep && target_jid == user_jid {
                    reconcile_well_known_pep_node_config(state, &user_jid, &node).await;
                }

                if let Some(preconditions) = &preconditions {
                    if let Err(error) =
                        enforce_publish_options(state, &target_jid, &node, preconditions).await
                    {
                        return vec![iq_to_xml(build_pubsub_error(iq, error))];
                    }
                }

                let result = state
                    .deps
                    .protocol
                    .pubsub_storage
                    .publish_item(&target_jid, &node, &item, Some(&user_jid), true)
                    .await;

                match result {
                    Ok(publish_result) => {
                        debug!(
                            node = %node,
                            item_id = %publish_result.item_id,
                            created = publish_result.node_created,
                            "PubSub item published via WebSocket"
                        );
                        pubsub_fanout::fan_out_publish(
                            state,
                            pubsub_fanout::FanOutRequest {
                                owner: &target_jid,
                                node: &node,
                                published_item: &item,
                                item_id: &publish_result.item_id,
                                publisher: Some(&user_jid),
                                is_pep,
                            },
                        )
                        .await;
                        // PEP → community feed bridge. Shadow-publish
                        // a typed feed entry on `community.<domain>`
                        // for mood / activity / tune / avatar /
                        // vCard4 PEP updates so the Feed pane
                        // surfaces user activity automatically.
                        // Throttled per-(user, kind); failure-silent
                        // (a bridge error MUST NOT fail the user's
                        // PEP publish).
                        if is_pep && target_jid == user_jid {
                            if let Ok(community_jid) = state
                                .tenant_of(&user_jid)
                                .services()
                                .community
                                .parse::<BareJid>()
                            {
                                let _ = state
                                    .deps
                                    .protocol
                                    .pep_feed_bridge
                                    .observe(
                                        &state.deps.protocol.pubsub_storage,
                                        &community_jid,
                                        &user_jid,
                                        &node,
                                        &item,
                                    )
                                    .await;
                            }
                        }
                        let response =
                            build_pubsub_publish_result(iq, &node, &publish_result.item_id);
                        return vec![iq_to_xml(response)];
                    }
                    Err(e) => {
                        warn!("PubSub publish failed: {}", e);
                        let error =
                            build_pubsub_error(iq, pubsub_publish_error_from_xmpp_error(&e));
                        return vec![iq_to_xml(error)];
                    }
                }
            }

            PubSubRequest::Items {
                node,
                max_items,
                item_ids,
            } => {
                if target_jid.to_string() == spaces_domain {
                    return handle_spaces_items(
                        iq,
                        state,
                        spaces_domain,
                        &user_jid,
                        &node,
                        max_items,
                        &item_ids,
                    )
                    .await;
                }

                if target_jid.to_string() == community_domain {
                    return handle_community_items(
                        iq,
                        state,
                        community_domain,
                        &node,
                        max_items,
                        &item_ids,
                    )
                    .await;
                }

                if target_jid.to_string() == extensions_domain {
                    let request = PubSubItemsRead {
                        target_jid: &target_jid,
                        requester_jid: &user_jid,
                        node: &node,
                        max_items,
                        item_ids: &item_ids,
                    };
                    return handle_extension_route_items(
                        iq,
                        state,
                        muc_domain,
                        authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                        request,
                    )
                    .await;
                }

                // XEP-0163: the server answers an extension bot's PEP reads
                // from its manifest profile. Any other node does not exist.
                if let Some(item) =
                    extension_bot_pep_item(state, &Jid::from(target_jid.clone()), &node)
                {
                    // XEP-0060 §6.5.8: a request for particular items gets
                    // only those.
                    let items: Vec<_> = std::iter::once(item)
                        .filter(|item| {
                            item_ids.is_empty()
                                || item.id.as_ref().is_some_and(|id| item_ids.contains(id))
                        })
                        .collect();
                    return vec![iq_to_xml(waddle_xmpp::pubsub::build_pubsub_items_result(
                        iq, &node, &items,
                    ))];
                }

                let is_pep = is_pep_self_or_to(iq, &target_jid, &user_jid);
                // A legacy Presence avatar node (e.g. created by an old pod
                // after the last startup sweep) is repaired on a peer's
                // read, so the avatar never stays hidden until the owner
                // republishes. Conditional + marker-aware, so owner choices
                // are kept; only Presence avatar nodes pay the write.
                if is_pep
                    && (node == waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_DATA
                        || node == waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_METADATA)
                {
                    let storage = &state.deps.protocol.pubsub_storage;
                    let is_presence = matches!(
                        storage.get_node(&target_jid, &node).await,
                        Ok(Some(existing))
                            if existing.config.access_model == waddle_xmpp::pubsub::AccessModel::Presence
                    );
                    if is_presence {
                        if let Err(error) =
                            storage.repair_legacy_avatar_node(&target_jid, &node).await
                        {
                            warn!(node = %node, error = %error, "Failed to repair legacy avatar node on read");
                        }
                    }
                }
                let decision = if is_pep {
                    crate::pubsub_authz::pep_read_decision(
                        &state.deps.protocol.pubsub_storage,
                        &crate::pubsub_authz::ContactDirectory::new(&state.deps.app_state.db_pool),
                        &target_jid,
                        &node,
                        &user_jid,
                    )
                    .await
                } else {
                    crate::pubsub_authz::can_subscribe(
                        &state.deps.protocol.pubsub_storage,
                        &target_jid,
                        &node,
                        &user_jid,
                        false,
                    )
                    .await
                    .map(|allowed| {
                        if allowed {
                            crate::pubsub_authz::ReadDecision::Allowed
                        } else {
                            crate::pubsub_authz::ReadDecision::Denied
                        }
                    })
                };
                match decision {
                    Ok(crate::pubsub_authz::ReadDecision::Allowed) => {}
                    Ok(crate::pubsub_authz::ReadDecision::PresenceSubscriptionRequired) => {
                        return vec![iq_to_xml(build_pubsub_error(
                            iq,
                            PubSubError::PresenceSubscriptionRequired,
                        ))];
                    }
                    Ok(crate::pubsub_authz::ReadDecision::NotInRosterGroup) => {
                        return vec![iq_to_xml(build_pubsub_error(
                            iq,
                            PubSubError::NotInRosterGroup,
                        ))];
                    }
                    Ok(crate::pubsub_authz::ReadDecision::Denied) => {
                        let node_meta = state
                            .deps
                            .protocol
                            .pubsub_storage
                            .get_node(&target_jid, &node)
                            .await
                            .ok()
                            .flatten();
                        let is_outcast = crate::pubsub_authz::effective_affiliation(
                            &state.deps.protocol.pubsub_storage,
                            &target_jid,
                            &node,
                            &user_jid,
                            is_pep,
                        )
                        .await
                        .is_ok_and(|affiliation| affiliation.is_outcast());
                        let error = if let Some(node_meta) = node_meta {
                            if is_outcast {
                                build_pubsub_error(iq, PubSubError::Forbidden)
                            } else if !is_pep
                                && matches!(
                                    node_meta.config.access_model,
                                    waddle_xmpp::pubsub::AccessModel::Whitelist
                                )
                            {
                                build_pubsub_error(iq, PubSubError::ClosedNode)
                            } else {
                                build_pubsub_error(iq, PubSubError::Forbidden)
                            }
                        } else {
                            build_pubsub_error(iq, PubSubError::NodeNotFound)
                        };
                        return vec![iq_to_xml(error)];
                    }
                    Err(error) => {
                        warn!(
                            node = %node,
                            error = %error,
                            "Failed to authorize PubSub items access"
                        );
                        let error = build_pubsub_error(iq, PubSubError::Forbidden);
                        return vec![iq_to_xml(error)];
                    }
                }

                let result = state
                    .deps
                    .protocol
                    .pubsub_storage
                    .get_items(&target_jid, &node, max_items, &item_ids)
                    .await;

                match result {
                    Ok(stored_items) => {
                        let items: Vec<_> =
                            stored_items.iter().map(|si| si.to_pubsub_item()).collect();
                        debug!(
                            node = %node,
                            count = items.len(),
                            "PubSub items retrieved via WebSocket"
                        );
                        let response = build_pubsub_items_result(iq, &node, &items);
                        return vec![iq_to_xml(response)];
                    }
                    Err(e) => {
                        warn!("PubSub items retrieval failed: {}", e);
                        let error = build_pubsub_error(iq, PubSubError::NodeNotFound);
                        return vec![iq_to_xml(error)];
                    }
                }
            }

            PubSubRequest::Retract {
                node,
                item_id,
                notify,
            } => {
                if !matches!(iq, xmpp_parsers::iq::Iq::Set { .. }) {
                    return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::BadRequest))];
                }

                if target_jid.to_string() == spaces_domain {
                    return handle_spaces_retract(
                        iq,
                        state,
                        muc_domain,
                        spaces_domain,
                        super::SpacesRetract {
                            node: &node,
                            item_id: &item_id,
                            notify,
                        },
                        authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                    )
                    .await
                    .into_iter()
                    .map(iq_to_xml)
                    .collect();
                }

                if target_jid.to_string() == community_domain {
                    return handle_community_retract(
                        iq,
                        state,
                        community_domain,
                        &node,
                        &item_id,
                        authenticated_session.map(ResolvedPrincipal::from_authenticated_session),
                    )
                    .await;
                }

                if super::story_attachments::is_story_attachment_node(&node, &target_jid) {
                    return super::story_attachments::handle_story_attachment_retract(
                        iq,
                        state,
                        &target_jid,
                        &node,
                        &item_id,
                        authenticated_session,
                    )
                    .await;
                }

                // Moderation decision (XEP-0501 stories): a story lives on its
                // author's own PEP node, whose owner is the account
                // (XEP-0163 §4, XEP-0060 §4.1: only an owner or the item's
                // publisher may retract). XEP-0060 has no moderator
                // affiliation, XEP-0501 defines no moderation retract, and a
                // personal story belongs to no community or space, so the
                // permission model has no authority a retract by the server
                // owner or a space moderator could rest on. The only
                // XMPP-native shapes (a foreign retract honoured on a global
                // role, or a service-granted owner affiliation on someone
                // else's PEP node) would invent semantics and break PEP
                // ownership, so another account's retract stays `forbidden`.
                // Abuse is bounded by `pubsub#item_expire` (24 h default) and
                // handled by blocking or account administration, not by
                // editing the author's node.
                if target_jid != user_jid {
                    let error = build_pubsub_error(iq, PubSubError::Forbidden);
                    return vec![iq_to_xml(error)];
                }

                if node == waddle_xmpp::xep::xep0402::PEP_NODE
                    && !is_valid_xep0402_bookmark_item_id(&item_id)
                {
                    // The store can hold bookmarks under an id that is not
                    // canonical (`Room@muc.example.com`): earlier releases
                    // stored ids as written. Such an item is retracted by
                    // its exact id so its owner can remove it; any other
                    // non-canonical id is refused.
                    let item_filter = [item_id.clone()];
                    match state
                        .deps
                        .protocol
                        .pubsub_storage
                        .get_items(&target_jid, &node, Some(1), &item_filter)
                        .await
                    {
                        Ok(items) if !items.is_empty() => {}
                        Ok(_) => {
                            let error = build_pubsub_error(iq, PubSubError::InvalidJid);
                            return vec![iq_to_xml(error)];
                        }
                        Err(e) => {
                            warn!("PubSub bookmark lookup before retract failed: {}", e);
                            let error = build_pubsub_error(iq, PubSubError::InternalServerError);
                            return vec![iq_to_xml(error)];
                        }
                    }
                }

                let result = state
                    .deps
                    .protocol
                    .pubsub_storage
                    .retract_item(&target_jid, &node, &item_id)
                    .await;

                match result {
                    Ok(retracted) => {
                        if retracted {
                            debug!(node = %node, item_id = %item_id, "PubSub item retracted via WebSocket");
                            pubsub_fanout::fan_out_pep_retract(
                                state,
                                pubsub_fanout::FanOutRetractRequest {
                                    owner: &target_jid,
                                    node: &node,
                                    item_id: &item_id,
                                },
                                notify,
                            )
                            .await;
                            if node == waddle_xmpp_core::xep0501::PUBSUB_NODE_STORIES {
                                if let Err(error) =
                                    super::story_attachments::cleanup_story_attachment_state(
                                        state,
                                        &target_jid,
                                        &item_id,
                                    )
                                    .await
                                {
                                    warn!(
                                        node = %node,
                                        item_id = %item_id,
                                        error = ?error,
                                        "Failed to clean story attachment state after accepted story retract"
                                    );
                                }
                            }
                            let response = build_pubsub_success(iq);
                            return vec![iq_to_xml(response)];
                        } else {
                            let error = build_pubsub_error(iq, PubSubError::ItemNotFound);
                            return vec![iq_to_xml(error)];
                        }
                    }
                    Err(e) => {
                        warn!("PubSub retract failed: {}", e);
                        let error = build_pubsub_error(iq, PubSubError::NodeNotFound);
                        return vec![iq_to_xml(error)];
                    }
                }
            }

            request => {
                let subscribed = match &request {
                    PubSubRequest::Subscribe { node, jid } => Some((node.clone(), jid.clone())),
                    _ => None,
                };
                let responses = handle_pubsub_admin_request(
                    iq,
                    state,
                    &target_jid,
                    &user_jid,
                    spaces_domain,
                    authenticated_session,
                    request,
                )
                .await;
                let succeeded = responses
                    .iter()
                    .all(|response| matches!(response, xmpp_parsers::iq::Iq::Result { .. }));
                let mut out: Vec<String> = responses.into_iter().map(iq_to_xml).collect();
                // XEP-0060 §12.20 / XEP-0163 §4: a new subscriber is sent
                // the last published item after the subscription result
                // when `pubsub#send_last_published_item` asks for it.
                if let (true, Some((node, subscriber)), Some(bound)) =
                    (succeeded, subscribed, phase.bound_jid())
                {
                    let other_resource = subscriber
                        .try_as_full()
                        .ok()
                        .filter(|full| *full != bound)
                        .cloned();
                    let recipient = match &other_resource {
                        Some(full) => Jid::from(full.clone()),
                        None => Jid::from(bound.clone()),
                    };
                    if let Some(message) = pubsub_fanout::last_item_for_new_subscription(
                        state,
                        &target_jid,
                        &node,
                        &recipient,
                    )
                    .await
                    {
                        match other_resource {
                            None => out.push(stanza_to_xml(&Stanza::Message(message))),
                            Some(full) => {
                                let _ = state
                                    .deps
                                    .protocol
                                    .connection_registry
                                    .try_send_to(&full, Stanza::Message(message));
                            }
                        }
                    }
                }
                return out;
            }
        }
    }
    Vec::new()
}

/// The node a PubSub request on the Spaces service names, when the request
/// must be refused for the Space node of an enrolled host-grant scope;
/// `Ok(None)` for a request that is never refused for it, and `Err` for a
/// request kind this build does not classify, which is refused.
fn enrolled_scope_guarded_node(request: &PubSubRequest) -> Result<Option<&str>, ()> {
    Ok(match request {
        PubSubRequest::Unsupported { .. } => None,
        PubSubRequest::Publish { node, .. }
        | PubSubRequest::Retract { node, .. }
        | PubSubRequest::Items { node, .. }
        | PubSubRequest::CreateNode { node }
        | PubSubRequest::ConfigureNode { node }
        | PubSubRequest::DeleteNode { node }
        | PubSubRequest::Subscribe { node, .. }
        | PubSubRequest::Unsubscribe { node, .. }
        | PubSubRequest::PurgeNode { node }
        | PubSubRequest::ConfigureNodeSet { node, .. }
        | PubSubRequest::AffiliationsGet { node }
        | PubSubRequest::AffiliationsSet { node, .. }
        | PubSubRequest::OwnerSubscriptionsGet { node }
        | PubSubRequest::OwnerSubscriptionsSet { node, .. } => Some(node),
        _ => return Err(()),
    })
}

/// The item id of a bot's single-item vCard4 node, as on the vCard4 node
/// every account has, and of its XEP-0084 §3.5 empty metadata.
const EXTENSION_BOT_PEP_ITEM_ID: &str = "current";

/// The PEP item the server publishes for an installed extension bot: a
/// XEP-0292 vCard4 with its name, description, `application` kind (§6) and
/// photo, and its XEP-0084 avatar. Until the server holds the manifest
/// avatar, the metadata disables avatar publishing (§3.5) and the data node
/// has no item. `None` for anything else.
fn extension_bot_pep_item(
    state: &WebSocketState,
    target: &Jid,
    node: &str,
) -> Option<waddle_xmpp::pubsub::PubSubItem> {
    use waddle_xmpp::xep::{xep0084, xep0292};

    if node != xep0292::PEP_NODE_VCARD4
        && node != xep0084::NODE_AVATAR_METADATA
        && node != xep0084::NODE_AVATAR_DATA
    {
        return None;
    }
    let bot = crate::server::extension_bot::installed_bot(
        &state.deps.default_services,
        &state.deps.protocol.extension_manager,
        target,
    )?;
    let avatar = bot
        .avatar
        .as_ref()
        .and_then(|avatar| state.deps.protocol.bot_avatars.get(avatar));
    let item = |id: &str, payload| {
        Some(waddle_xmpp::pubsub::PubSubItem::new(
            Some(id.to_string()),
            Some(payload),
        ))
    };
    match (node, avatar) {
        (xep0084::NODE_AVATAR_DATA, avatar) => {
            let avatar = avatar?;
            item(avatar.id(), avatar.data())
        }
        (xep0084::NODE_AVATAR_METADATA, Some(avatar)) => item(avatar.id(), avatar.metadata()),
        (xep0084::NODE_AVATAR_METADATA, None) => item(
            EXTENSION_BOT_PEP_ITEM_ID,
            Element::builder("metadata", xep0084::NS_AVATAR_METADATA).build(),
        ),
        (_, avatar) => {
            let mut vcard = xep0292::VCard4::new()
                .with_full_name(bot.name)
                .with_kind(xep0292::KIND_APPLICATION);
            if let Some(description) = bot.description {
                vcard = vcard.with_note(description);
            }
            if let Some(avatar) = avatar {
                vcard = vcard.with_photo(avatar.vcard4_photo_uri());
            }
            item(
                EXTENSION_BOT_PEP_ITEM_ID,
                xep0292::build_vcard4_element(&vcard),
            )
        }
    }
}

/// The `<not-allowed/>` text for a request on the account's own PEP
/// service that would change the identity-provider-owned picture or
/// remove the vCard4 card carrying the name and picture.
///
/// XEP-0084 avatar data and metadata are entirely provider owned, so
/// every publish, retract, purge and delete is refused. vCard4 also
/// carries client-owned fields, so its publishes are reconciled by
/// [`reconcile_own_vcard4_publish`] instead; only removals are
/// refused here.
fn provider_owned_node_refusal(request: &PubSubRequest) -> Option<&'static str> {
    let (node, removes) = match request {
        PubSubRequest::Publish { node, .. } => (node, false),
        PubSubRequest::Retract { node, .. }
        | PubSubRequest::PurgeNode { node }
        | PubSubRequest::DeleteNode { node } => (node, true),
        _ => return None,
    };
    if node == NODE_AVATAR_DATA || node == NODE_AVATAR_METADATA {
        return Some(ProviderOwnedField::Picture.refusal_text());
    }
    if removes && node == PEP_NODE_VCARD4 {
        return Some(VCARD4_REMOVAL_REFUSAL);
    }
    None
}

/// Reconcile a client's publish to its own vCard4 node against the
/// stored item (`crate::profile::owned_fields`). Returns the item to
/// store, or the serialized error response.
async fn reconcile_own_vcard4_publish(
    iq: &xmpp_parsers::iq::Iq,
    (response_from, response_to): (Option<&str>, Option<&str>),
    state: &WebSocketState,
    owner: &BareJid,
    mut item: waddle_xmpp::pubsub::PubSubItem,
) -> Result<waddle_xmpp::pubsub::PubSubItem, String> {
    let Some(payload) = item.payload.as_ref() else {
        return Err(iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::PayloadRequired,
        )));
    };
    if !is_vcard4_element(payload) {
        return Err(iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::InvalidPayload,
        )));
    }
    let stored = match state
        .deps
        .protocol
        .pubsub_storage
        .get_items(owner, PEP_NODE_VCARD4, Some(1), &[])
        .await
    {
        Ok(items) => items,
        Err(error) => {
            warn!(%error, "Failed to read the stored vCard4 before a client publish");
            return Err(iq_to_xml(build_pubsub_error(
                iq,
                PubSubError::InternalServerError,
            )));
        }
    };
    // An unparsable stored item holds no owned values, so a publish
    // that carries a name or picture is refused rather than adopted.
    let stored = stored
        .into_iter()
        .next()
        .and_then(|item| item.payload_xml)
        .and_then(|xml| xml.parse::<Element>().ok());
    match reconcile_client_vcard4(stored.as_ref(), payload) {
        Ok(card) => {
            item.payload = Some(card);
            Ok(item)
        }
        Err(field) => Err(build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            not_allowed_iq_error(field.refusal_text()),
        )),
    }
}

/// A stories item must be a story entry with one enclosure (XEP-0501
/// §"Pubsub Stories profile"); the stored entry names the authenticated
/// publisher as its author so an item cannot claim another identity.
fn stamp_story_publish(
    mut item: waddle_xmpp::pubsub::PubSubItem,
    publisher: &BareJid,
) -> Result<waddle_xmpp::pubsub::PubSubItem, PubSubError> {
    let payload = item.payload.as_ref().ok_or(PubSubError::PayloadRequired)?;
    let item_id = item.id.as_deref().unwrap_or_default();
    item.payload = Some(
        waddle_xmpp_core::xep0501::stamp_story_author(item_id, payload, publisher.as_str())
            .ok_or(PubSubError::InvalidPayload)?,
    );
    Ok(item)
}

fn validate_xep0402_bookmark_publish_request(
    item: &waddle_xmpp::pubsub::PubSubItem,
) -> Result<(), PubSubError> {
    let Some(item_id) = item.id.as_deref() else {
        return Err(PubSubError::InvalidJid);
    };
    if !is_valid_xep0402_bookmark_item_id(item_id) {
        return Err(PubSubError::InvalidJid);
    }
    if item.payload.is_none() {
        return Err(PubSubError::BadRequest);
    }
    Ok(())
}

/// A XEP-0402 item id must be a room's canonical bare JID with a localpart.
/// The id is stored and matched as written, so a spelling the `jid` parser
/// would fold is refused rather than stored as a second key for one room.
fn is_valid_xep0402_bookmark_item_id(item_id: &str) -> bool {
    waddle_xmpp::xep::xep0402::parse_bookmark_item_id(item_id).is_ok_and(|jid| jid.node().is_some())
}

fn pubsub_publish_error_from_xmpp_error(error: &waddle_xmpp::XmppError) -> PubSubError {
    match error {
        // XEP-0060 §7.1.3.3 / §7.1.3.4: typed payload-shape variants
        // carry their pubsub-error subcondition explicitly. Match on
        // type, not on substring (CLAUDE.md typed-payloads rule).
        waddle_xmpp::XmppError::PubSubPayloadRequired(_) => PubSubError::PayloadRequired,
        waddle_xmpp::XmppError::PubSubInvalidPayload(_) => PubSubError::InvalidPayload,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::BadRequest,
            ..
        } => PubSubError::BadRequest,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::ItemNotFound,
            ..
        } => PubSubError::NodeNotFound,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::Forbidden,
            ..
        }
        | waddle_xmpp::XmppError::PermissionDenied(_) => PubSubError::Forbidden,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::InternalServerError,
            ..
        }
        | waddle_xmpp::XmppError::Internal(_) => PubSubError::InternalServerError,
        _ => PubSubError::Forbidden,
    }
}

/// Bring a well-known PEP node's stored config into line with
/// `NodeConfig::reconciled_for_node` BEFORE a publish lands its item:
/// the current `NodeConfig::pep_for_node` defaults for most nodes.
///
/// Use case: an earlier version of Waddle auto-created the
/// `urn:xmpp:vcard4` node with `AccessModel::Presence` (the bare
/// `pep_default()`). After XEP-0292 §6.1 was wired through
/// `pep_for_node` the canonical access model is `Open`, but the
/// already-created node stays on the old config until something
/// explicitly reconfigures it. A user retrying their first vCard4
/// publish after upgrading would otherwise still be invisible to
/// non-roster peers. We reconcile the config in-place so the next
/// publish lands on a spec-conformant node.
///
/// Avatar nodes are repaired only from the legacy Presence default and
/// never after the owner configured them (see `NodeConfig::reconciled_for_node`).
///
/// The joined-spaces node is not reset to its defaults: its stored config
/// is rewritten only when its privacy and durability invariants
/// (`NodeConfig::normalize_waddle_joined_spaces`) do not hold, and then
/// with those invariants forced onto it, so a `max_items` the owner chose
/// within the node's bound survives the publish.
///
/// Scope is deliberately narrow: only nodes whose well-known defaults
/// differ from ad-hoc PEP defaults (`urn:xmpp:vcard4`, the avatar
/// nodes, DND, joined-spaces) — we don't bulk-rewrite arbitrary user
/// node configs here.
/// XEP-0060 §7.1.5 publish-options preconditions.
///
/// An existing node must already satisfy every field, or the publish fails
/// with `<conflict/>` and `<precondition-not-met/>`. A missing node is
/// auto-created with its default configuration changed only by the
/// preconditions; a precondition the node's pinned privacy and durability
/// invariants would override (for example a non-whitelist access model on a
/// whitelist-pinned node) cannot be honoured and fails the same way.
async fn enforce_publish_options(
    state: &WebSocketState,
    owner: &BareJid,
    node: &str,
    preconditions: &waddle_xmpp_core::pubsub::NodeConfigPatch,
) -> Result<(), PubSubError> {
    let storage = &state.deps.protocol.pubsub_storage;
    let internal = |error: waddle_xmpp::XmppError| {
        warn!(node, %error, "Failed to evaluate publish-options preconditions");
        PubSubError::InternalServerError
    };
    if let Some(existing) = storage.get_node(owner, node).await.map_err(internal)? {
        return if preconditions.met_by(node, &existing.config) {
            Ok(())
        } else {
            Err(PubSubError::PreconditionNotMet)
        };
    }
    let defaults = waddle_xmpp_core::pubsub::NodeConfig::pep_for_node(node);
    let prospective = crate::pubsub::bounded_node_config(
        node,
        &preconditions.apply_for_node(node, defaults.clone()),
    );
    if !preconditions.met_by(node, &prospective) {
        return Err(PubSubError::PreconditionNotMet);
    }
    let (created, was_created) = storage
        .get_or_create_node(owner, node)
        .await
        .map_err(internal)?;
    if !was_created {
        // A concurrent publish created the node first: it is an existing node.
        return if preconditions.met_by(node, &created.config) {
            Ok(())
        } else {
            Err(PubSubError::PreconditionNotMet)
        };
    }
    if prospective != defaults {
        storage
            .update_node_config(owner, node, &prospective)
            .await
            .map_err(internal)?;
    }
    Ok(())
}

async fn reconcile_well_known_pep_node_config(state: &WebSocketState, owner: &BareJid, node: &str) {
    if node != waddle_xmpp_core::pubsub::PEP_NODE_VCARD4
        && node != waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_DATA
        && node != waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_METADATA
        && node != waddle_xmpp_core::pubsub::PEP_NODE_WADDLE_DND
        && node != waddle_xmpp_core::pubsub::PEP_NODE_WADDLE_JOINED_SPACES
    {
        return;
    }
    let storage = &state.deps.protocol.pubsub_storage;
    if node == waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_DATA
        || node == waddle_xmpp_core::pubsub::PEP_NODE_AVATAR_METADATA
    {
        if let Err(error) = storage.repair_legacy_avatar_node(owner, node).await {
            warn!(node, error = %error, "Failed to repair legacy avatar node on publish");
        }
        return;
    }
    let existing = match storage.get_node(owner, node).await {
        Ok(Some(node)) => node,
        Ok(None) => return,
        Err(error) => {
            warn!(
                node,
                error = %error,
                "Failed to read PEP node config for reconcile-on-publish; \
                 letting publish proceed against whatever config is stored"
            );
            return;
        }
    };
    let Some(reconciled) =
        waddle_xmpp_core::pubsub::NodeConfig::reconciled_for_node(node, &existing.config)
    else {
        return;
    };
    if let Err(error) = storage.update_node_config(owner, node, &reconciled).await {
        warn!(
            node,
            error = %error,
            "Failed to reconcile PEP node config on publish; \
             publish will proceed against the divergent config"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsubscribe_uses_the_enrolled_space_guard() {
        let request = PubSubRequest::Unsubscribe {
            node: "engineering".to_owned(),
            jid: "alice@example.test".parse().expect("fixture JID"),
            subid: Some("subscription-id".to_owned()),
        };

        assert_eq!(
            enrolled_scope_guarded_node(&request),
            Ok(Some("engineering"))
        );
    }
}
