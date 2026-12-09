use super::community_rsvp::{
    handle_community_rsvp_publish, is_rsvp_item_id, is_well_formed_rsvp_item,
};
use super::session_jid::session_bare_jid;
use super::{
    build_pubsub_error, build_pubsub_publish_result, iq_to_xml, spaces_node_mutation_allowed, warn,
    BareJid, PubSubError, PubSubItem, Session, WebSocketState,
};
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::ResolvedPrincipal;

/// Publish to a community pubsub node — the XEP-0472 social feed at
/// `urn:xmpp:pubsub-social-feed:1` or the xCal events node. Both live on
/// `community.<domain>` (distinct from the spaces service so the spaces
/// enumeration only returns real spaces). Both are member-postable
/// (gated by the node's pubsub publish-model); a calendar event is changed
/// only by its organiser or a community owner. The standard pubsub fan-out runs
/// either way so subscribers see new posts in real time. XEP-0501 stories
/// are not here: they live on each author's own PEP service.
pub(super) async fn handle_community_publish(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_domain: &str,
    node: &str,
    item: PubSubItem,
    principal: Option<ResolvedPrincipal<'_>>,
) -> Vec<String> {
    let session = principal.map(ResolvedPrincipal::session);
    if node != waddle_xmpp_core::xep0472::PUBSUB_NODE_FEED
        && node != waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS
    {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))];
    }
    // RSVP carve-out: the events node accepts per-attendee RSVP items
    // from any authenticated session, outside the organiser-or-owner
    // rule for events. Each user owns their own RSVP
    // item (`<master-uid>-rsvp-<localpart>`) carrying a single
    // attendee whose URI bare-JID matches the publisher. This keeps
    // RSVPs scoped to the publishing user and avoids granting
    // Publisher affiliation on the master events node.
    if node == waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS && session.is_some() {
        let user_domain = super::session_jid::session_domain(session);
        if user_domain.is_some_and(|domain| is_well_formed_rsvp_item(session, &domain, &item)) {
            return handle_community_rsvp_publish(iq, state, community_domain, node, item).await;
        }
    }
    handle_community_non_bookmark_publish(iq, state, community_domain, node, item, session).await
}

/// The authenticated publisher permitted to post to an open community
/// node, or `None` if the request is not authorized.
///
/// The feed is member-postable: any authenticated member may
/// post when the node's `publish_model` is Open. This honors the node's
/// configured pubsub publish-model via `can_publish` rather than the
/// owner-only Spaces structural gate, while still requiring an
/// authenticated session and rejecting outcasts. The returned JID is
/// the server-side session principal — the value the service stamps as
/// the item publisher (XEP-0060 §7.1.2.1).
pub(super) async fn community_member_publisher(
    state: &WebSocketState,
    session: Option<&Session>,
    community_jid: &BareJid,
    node: &str,
) -> Result<Option<BareJid>, String> {
    let Some(session) = session else {
        return Ok(None);
    };
    let entity = session_bare_jid(session)
        .map_err(|_| "invalid session JID for community publish".to_string())?;
    let allowed = crate::pubsub_authz::can_publish(
        &crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid),
        community_jid,
        node,
        &entity,
        false,
    )
    .await
    .map_err(|error| format!("can_publish failed for community node: {error}"))?;
    Ok(allowed.then_some(entity))
}

/// Publish a non-bookmark item to a community pubsub node. Used by
/// `handle_community_publish` (feed + calendar events on
/// `community.<domain>`). Both are member-postable (gated
/// by the node's pubsub publish-model via `community_member_publisher`)
/// and the item is stamped with the server-derived publisher; a calendar
/// event that exists is changed only by its organiser or a community
/// owner ([`authorize_event_publish`]). Validated RSVP items are handled
/// earlier. Either way the standard pubsub fan-out runs so subscribers
/// see new posts in real time.
async fn handle_community_non_bookmark_publish(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_domain: &str,
    node: &str,
    mut item: PubSubItem,
    session: Option<&Session>,
) -> Vec<String> {
    let Ok(community_jid) = community_domain.parse::<BareJid>() else {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::InvalidJid))];
    };
    // Resolve the node before authorizing or mutating it. Community nodes
    // are bootstrapped at startup; checking existence first keeps the
    // error semantics correct (NodeNotFound, not a misleading Forbidden)
    // for the deleted-node edge case.
    match crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, &community_jid)
        .get_node(&community_jid, node)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))],
        Err(error) => {
            warn!(node, error = %error, "Failed to resolve community node for publish");
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))];
        }
    }
    // The feed is member-postable and the service stamps the authenticated
    // publisher on each item. A calendar event is written by whoever
    // `authorize_event_publish` lets through, in the organiser's name.
    // A storage/permission backend failure is an internal error, not an
    // authorization denial.
    if node == waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS {
        let writer =
            match authorize_event_publish(state, session, &community_jid, node, &item).await {
                Ok(writer) => writer,
                Err(error) => return vec![iq_to_xml(build_pubsub_error(iq, error))],
            };
        return publish_event(iq, state, &community_jid, node, item, writer).await;
    }
    let publisher = match community_member_publisher(state, session, &community_jid, node).await {
        Ok(Some(entity)) => entity,
        Ok(None) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))],
        Err(error) => {
            warn!(node, error = %error, "Failed to authorize community member publish");
            return vec![iq_to_xml(build_pubsub_error(
                iq,
                PubSubError::InternalServerError,
            ))];
        }
    };

    // The feed is a shared, open-publish node, so the service binds
    // each item to its author: stamp the authenticated JID into Atom author
    // fields so a member cannot impersonate another. The storage write below
    // atomically refuses cross-publisher item-id clobbering.
    let Some(payload) = item.payload.as_ref() else {
        return vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::PayloadRequired,
        ))];
    };
    // The service assigns the item id when the publisher omits it
    // (XEP-0060 §7.1.2.1) so the alternate link below can name it.
    let item_id = item
        .id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if waddle_xmpp_core::xep0472::parse_feed_entry(&item_id, payload).is_none() {
        return vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::InvalidPayload,
        ))];
    }
    let stamped =
        waddle_xmpp_core::xep0472::stamp_feed_entry_author(payload, &publisher.to_string());
    // XEP-0472 §"Publishing a Post": the `xmpp:` alternate link
    // "SHOULD be inserted at server side".
    let href = format!(
        "xmpp:{community_domain}?;node={};item={}",
        urlencoding::encode(node),
        urlencoding::encode(&item_id)
    );
    item.payload = Some(waddle_xmpp_core::xep0472::ensure_feed_entry_xmpp_link(
        &stamped, &href,
    ));
    item.id = Some(item_id);

    let publish_result =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, &community_jid)
            .publish_item_if_missing_or_publisher(&community_jid, node, &item, &publisher, false)
            .await;
    finish_community_publish(
        iq,
        state,
        &community_jid,
        node,
        &item,
        Some(&publisher),
        publish_result,
    )
    .await
}

/// Who is writing a calendar event item, once allowed to.
enum EventWriter {
    /// A member creating an event or changing one they organise. The store
    /// refuses the write if the item exists and is someone else's.
    Organiser(BareJid),
    /// A community owner. `organiser` is who the event stays with: the
    /// account that created it, the owner for a new one, and no one for an
    /// item stored without a publisher (an event from before organisers
    /// were recorded, or a reply item).
    Owner { organiser: Option<BareJid> },
}

/// Decide whether the sender may publish the calendar item `item` (#2932).
///
/// Any member the node's publish model admits (`can_publish`, so not an
/// outcast) creates an event and becomes its organiser. Changing an
/// existing event is for its organiser, checked by the store in the same
/// transaction as the write, and for community owners
/// (`spaces_node_mutation_allowed`). Only an owner writes an item whose id
/// has the shape of a reply (`<uid>-rsvp-<localpart>`) outside the reply
/// carve-out, so a member cannot store an event that reads as someone's
/// reply.
async fn authorize_event_publish(
    state: &WebSocketState,
    session: Option<&Session>,
    community_jid: &BareJid,
    node: &str,
    item: &PubSubItem,
) -> Result<EventWriter, PubSubError> {
    let is_reply_id = item.id.as_deref().is_some_and(is_rsvp_item_id);
    let is_owner = spaces_node_mutation_allowed(
        state,
        session.map(ResolvedPrincipal::from_authenticated_session),
        node,
    )
    .await
    .map_err(|error| {
        warn!(node, error = %error, "Failed to authorize community owner event publish");
        PubSubError::InternalServerError
    })?;
    if is_owner {
        let Some(owner) = session.and_then(|session| session_bare_jid(session).ok()) else {
            return Ok(EventWriter::Owner { organiser: None });
        };
        let existing = match item.id.as_ref() {
            Some(item_id) => crate::server::routes::websocket::handlers::tenant_stores::pubsub(
                state,
                community_jid,
            )
            .get_items(community_jid, node, None, std::slice::from_ref(item_id))
            .await
            .map_err(|error| {
                warn!(node, error = %error, "Failed to read the event an owner is changing");
                PubSubError::InternalServerError
            })?
            .into_iter()
            .next(),
            None => None,
        };
        let organiser = match existing {
            Some(existing) => existing.publisher,
            None if is_reply_id => None,
            None => Some(owner),
        };
        return Ok(EventWriter::Owner { organiser });
    }
    let member = community_member_publisher(state, session, community_jid, node)
        .await
        .map_err(|error| {
            warn!(node, error = %error, "Failed to authorize community member event publish");
            PubSubError::InternalServerError
        })?
        .ok_or(PubSubError::Forbidden)?;
    if is_reply_id {
        return Err(PubSubError::Forbidden);
    }
    match item.payload.as_ref() {
        None => Err(PubSubError::PayloadRequired),
        Some(payload) if !waddle_xmpp_core::xcal::is_vcalendar_element(payload) => {
            Err(PubSubError::InvalidPayload)
        }
        Some(_) => Ok(EventWriter::Organiser(member)),
    }
}

/// Store a calendar event item for `writer` with its organiser written by
/// the service, and notify subscribers.
async fn publish_event(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    mut item: PubSubItem,
    writer: EventWriter,
) -> Vec<String> {
    let organiser = match &writer {
        EventWriter::Organiser(member) => Some(member),
        EventWriter::Owner { organiser } => organiser.as_ref(),
    };
    if let Some(organiser) = organiser {
        item.payload = item.payload.map(|payload| {
            if waddle_xmpp_core::xcal::is_vcalendar_element(&payload) {
                waddle_xmpp_core::xcal::stamp_event_organizer(&payload, organiser)
            } else {
                payload
            }
        });
    }
    let store =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid);
    let publish_result = match &writer {
        EventWriter::Organiser(member) => {
            store
                .publish_item_if_missing_or_publisher(community_jid, node, &item, member, false)
                .await
        }
        EventWriter::Owner { organiser } => {
            store
                .publish_item(community_jid, node, &item, organiser.as_ref(), false)
                .await
        }
    };
    finish_community_publish(iq, state, community_jid, node, &item, None, publish_result).await
}

/// Answer a community publish: notify subscribers of a stored item, or map
/// the store's refusal to its PubSub error.
async fn finish_community_publish(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    item: &PubSubItem,
    publisher: Option<&BareJid>,
    publish_result: Result<waddle_xmpp::pubsub::PublishResult, waddle_xmpp::XmppError>,
) -> Vec<String> {
    match publish_result {
        Ok(result) => {
            pubsub_fanout::fan_out_publish(
                state,
                pubsub_fanout::FanOutRequest {
                    owner: community_jid,
                    node,
                    published_item: item,
                    item_id: &result.item_id,
                    publisher,
                    is_pep: false,
                },
            )
            .await;
            vec![iq_to_xml(build_pubsub_publish_result(
                iq,
                node,
                &result.item_id,
            ))]
        }
        Err(error) => {
            warn!(node, error = %error, "Failed to publish community item");
            vec![iq_to_xml(build_pubsub_error(
                iq,
                community_publish_error_from_xmpp(&error),
            ))]
        }
    }
}

fn community_publish_error_from_xmpp(error: &waddle_xmpp::XmppError) -> PubSubError {
    match error {
        waddle_xmpp::XmppError::PubSubPayloadRequired(_) => PubSubError::PayloadRequired,
        waddle_xmpp::XmppError::PubSubInvalidPayload(_) => PubSubError::InvalidPayload,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::Forbidden,
            ..
        }
        | waddle_xmpp::XmppError::PermissionDenied(_) => PubSubError::Forbidden,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::ItemNotFound,
            ..
        } => PubSubError::NodeNotFound,
        waddle_xmpp::XmppError::Stanza {
            condition: waddle_xmpp::StanzaErrorCondition::BadRequest,
            ..
        } => PubSubError::BadRequest,
        _ => PubSubError::InternalServerError,
    }
}
