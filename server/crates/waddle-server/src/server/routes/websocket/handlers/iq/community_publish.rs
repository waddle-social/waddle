use super::calendar_authority::is_calendar_owner;
use super::community_rsvp::{handle_community_rsvp_publish, is_well_formed_rsvp_item};
use super::session_jid::session_bare_jid;
use super::{
    build_pubsub_error, build_pubsub_publish_result, build_xmpp_error_response, iq_to_xml, warn,
    BareJid, PubSubError, PubSubItem, Session, WebSocketState,
};
use crate::meeting_rooms::{
    cancels_the_last_occurrence, MeetingRooms, PublishRefusal, ROOMS_PER_ORGANISER,
};
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::ResolvedPrincipal;
use waddle_xmpp_core::xcal::is_rsvp_item_id;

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
        // The service assigns the item id when the publisher omits it
        // (XEP-0060 §7.1.2.1), so the event's uid can be checked against it.
        item.id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        let organiser =
            match authorize_event_publish(state, session, &community_jid, node, &item).await {
                Ok(organiser) => organiser,
                Err(error) => return vec![iq_to_xml(build_pubsub_error(iq, error))],
            };
        let sender = session.and_then(|session| session_bare_jid(session).ok());
        return publish_event(
            iq,
            state,
            &community_jid,
            node,
            item,
            organiser,
            sender.as_ref(),
        )
        .await;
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

/// Decide whether the sender may publish the calendar item `item` (#2932),
/// and who organises it: `None` only for an item stored without a publisher
/// (an event from before organisers were recorded, or a reply item), which
/// only an owner writes.
///
/// Any member the node's publish model admits (`can_publish`, so not an
/// outcast) creates an event and becomes its organiser. A member's item holds
/// only the event its id names ([`vevents_belong_to_item`]), so owning the
/// item id is owning the event, its changed dates and its cancelled ones.
/// Changing an existing event is for its organiser and for community owners
/// ([`is_calendar_owner`]); an owner's change keeps the organiser.
/// Either way the store checks the organiser in the same transaction as the
/// write. Only an owner writes an item whose id has the shape of a reply
/// (`<uid>-rsvp-<localpart>`) outside the reply carve-out, so a member cannot
/// store an event that reads as someone's reply.
///
/// [`vevents_belong_to_item`]: waddle_xmpp_core::xcal::vevents_belong_to_item
async fn authorize_event_publish(
    state: &WebSocketState,
    session: Option<&Session>,
    community_jid: &BareJid,
    node: &str,
    item: &PubSubItem,
) -> Result<Option<BareJid>, PubSubError> {
    let Some(item_id) = item.id.as_deref() else {
        return Err(PubSubError::BadRequest);
    };
    let is_reply_id = is_rsvp_item_id(item_id);
    let Some(session) = session else {
        return Err(PubSubError::Forbidden);
    };
    let sender = session_bare_jid(session).map_err(|_| {
        warn!(node, "Invalid session JID for a calendar event publish");
        PubSubError::InternalServerError
    })?;
    if is_calendar_owner(state, community_jid, &sender).await {
        let owner = sender;
        let existing =
            crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid)
                .get_items(community_jid, node, None, &[item_id.to_owned()])
                .await
                .map_err(|error| {
                    warn!(node, error = %error, "Failed to read the event an owner is changing");
                    PubSubError::InternalServerError
                })?
                .into_iter()
                .next();
        return Ok(match existing {
            Some(existing) => existing.publisher,
            None if is_reply_id => None,
            None => Some(owner),
        });
    }
    let member = community_member_publisher(state, Some(session), community_jid, node)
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
        Some(payload) if !waddle_xmpp_core::xcal::vevents_belong_to_item(payload, item_id) => {
            Err(PubSubError::Forbidden)
        }
        Some(_) => Ok(Some(member)),
    }
}

/// Store a calendar event item in the name of `organiser`, written into it
/// by the service, and notify subscribers.
///
/// With an organiser the store writes only if the item is new or still
/// theirs, in the same transaction as the write: an owner's change made
/// while the event was cancelled and created again by someone else is
/// refused, not written over the new event. An item without an organiser
/// is written as it stands, by an owner.
///
/// A publish that would cancel the event's last remaining occurrence is
/// refused: that is cancelling the event, done by retracting it. Someone
/// who may not change the event is told that instead.
///
/// An event is checked and stamped with its dedicated room before the write
/// and its room is provisioned after it ([`MeetingRooms`]); subscribers are
/// notified of the event as it is stored once both are done. A reply-shaped
/// item an owner writes is no event and is left alone.
async fn publish_event(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    mut item: PubSubItem,
    organiser: Option<BareJid>,
    sender: Option<&BareJid>,
) -> Vec<String> {
    let store =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid);
    let event_id = item.id.clone().filter(|id| !is_rsvp_item_id(id));
    // An event the service cannot read is not stored: the rules below, and
    // everything that reads the calendar, would each make something else of
    // it. A reply-shaped item is checked as a reply, elsewhere.
    let is_reply = item.id.as_deref().is_some_and(is_rsvp_item_id);
    let unreadable = !is_reply
        && item.payload.as_ref().is_some_and(|payload| {
            waddle_xmpp_core::xcal::is_vcalendar_element(payload)
                && waddle_xmpp_core::xcal::parse_vcalendar_item(
                    item.id.as_deref().unwrap_or_default(),
                    payload,
                )
                .is_none()
        });
    if unreadable {
        return vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::InvalidPayload,
        ))];
    }
    let meetings = event_id
        .as_ref()
        .and_then(|_| MeetingRooms::of(state, community_jid));
    let previous = match event_id.as_ref() {
        None => None,
        Some(event_id) => match store
            .get_items(community_jid, node, None, std::slice::from_ref(event_id))
            .await
        {
            Ok(items) => items.into_iter().next(),
            Err(error) => {
                warn!(node, error = %error, "Failed to read the event a publish replaces");
                return vec![iq_to_xml(build_pubsub_error(
                    iq,
                    PubSubError::InternalServerError,
                ))];
            }
        },
    };
    // Someone else's event is refused before any rule looks at it, with or
    // without meeting rooms; the store's own check, in the write, covers a
    // concurrent one.
    if let (Some(organiser), Some(previous)) = (organiser.as_ref(), previous.as_ref()) {
        if previous.publisher.as_ref() != Some(organiser) {
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
        }
    }
    // Cancelling the last remaining occurrence is cancelling the event,
    // which is a retract (#1573). Whoever gets here may change the event.
    if previous
        .as_ref()
        .is_some_and(|stored| cancels_the_last_occurrence(stored, &item, chrono::Utc::now()))
    {
        return vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::LastOccurrence,
        ))];
    }
    if let Some(meetings) = meetings.as_ref() {
        if let Err(refusal) = meetings
            .prepare(&mut item, organiser.as_ref(), previous.as_ref())
            .await
        {
            return meeting_refusal(iq, refusal);
        }
    }
    let publish_result = match &organiser {
        Some(organiser) => {
            item.payload = item.payload.map(|payload| {
                if waddle_xmpp_core::xcal::is_vcalendar_element(&payload) {
                    waddle_xmpp_core::xcal::stamp_event_organizer(&payload, organiser)
                } else {
                    payload
                }
            });
            store
                .publish_item_if_missing_or_publisher(community_jid, node, &item, organiser, false)
                .await
        }
        None => {
            store
                .publish_item(community_jid, node, &item, None, false)
                .await
        }
    };
    if publish_result.is_ok() {
        if let (Some(meetings), Some(event_id)) = (meetings.as_ref(), event_id.as_ref()) {
            if let Some(stamped) = meetings
                .published(event_id, sender, previous.as_ref())
                .await
            {
                item = stamped;
            }
        }
    }
    finish_community_publish(iq, state, community_jid, node, &item, None, publish_result).await
}

/// The error a publish the meeting rules refuse is answered with.
fn meeting_refusal(iq: &xmpp_parsers::iq::Iq, refusal: PublishRefusal) -> Vec<String> {
    match refusal {
        PublishRefusal::ForeignRoom => {
            vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NotAcceptable))]
        }
        PublishRefusal::VisitorsDisabled => vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::VisitorsDisabled,
        ))],
        PublishRefusal::TooManyVisitors => vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::TooManyVisitors,
        ))],
        PublishRefusal::TooManyRooms => vec![build_xmpp_error_response(
            iq,
            waddle_xmpp::XmppError::Stanza {
                condition: waddle_xmpp::StanzaErrorCondition::ResourceConstraint,
                error_type: waddle_xmpp::StanzaErrorType::Wait,
                text: Some(format!(
                    "An organiser may have {ROOMS_PER_ORGANISER} events with a dedicated room. Cancel one first."
                )),
            },
        )],
        PublishRefusal::Unavailable => vec![iq_to_xml(build_pubsub_error(
            iq,
            PubSubError::InternalServerError,
        ))],
    }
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
