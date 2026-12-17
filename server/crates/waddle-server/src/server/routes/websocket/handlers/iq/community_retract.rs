use super::calendar_authority::{administers_event_room, is_calendar_owner};
use super::community_publish::community_member_publisher;
use super::session_jid::session_bare_jid;
use super::{
    build_pubsub_error, build_pubsub_success, iq_to_xml, spaces_node_mutation_allowed, warn,
    BareJid, PubSubError, Session, WebSocketState,
};
use crate::meeting_rooms::MeetingRooms;
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::ResolvedPrincipal;
use waddle_xmpp::pubsub::StoredItem;
use waddle_xmpp_core::xcal::is_rsvp_item_id;

pub(super) async fn handle_community_retract(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    community_domain: &str,
    node: &str,
    item_id: &str,
    principal: Option<ResolvedPrincipal<'_>>,
) -> Vec<String> {
    let session = principal.map(ResolvedPrincipal::session);
    if node != waddle_xmpp_core::xep0472::PUBSUB_NODE_FEED
        && node != waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS
    {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))];
    }
    let Ok(community_jid) = community_domain.parse::<BareJid>() else {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::InvalidJid))];
    };
    let authorized = if node == waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS {
        authorize_event_retract(state, session, &community_jid, node, item_id).await
    } else {
        authorize_feed_retract(state, session, &community_jid, node, item_id).await
    };
    let grant = match authorized {
        Ok(grant) => grant,
        Err(error) => return vec![iq_to_xml(build_pubsub_error(iq, error))],
    };
    let store =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, &community_jid);
    // A cancelled event's dedicated room is settled from the event as it
    // stood, so it is read before it is deleted.
    let is_event = node == waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS;
    let cancelled = if is_event && !is_rsvp_item_id(item_id) {
        match stored_item(state, &community_jid, node, item_id).await {
            Ok(stored) => stored,
            Err(error) => return vec![iq_to_xml(build_pubsub_error(iq, error))],
        }
    } else {
        None
    };
    let deleted = match &grant {
        RetractGrant::Any => store.retract_item(&community_jid, node, item_id).await,
        RetractGrant::IfPublisher(publisher) => {
            store
                .retract_item_if_publisher(&community_jid, node, item_id, publisher)
                .await
        }
        RetractGrant::IfUnchanged(read) => {
            store
                .retract_item_if_unchanged(&community_jid, node, read)
                .await
        }
    };
    match deleted {
        Ok(true) => {
            if is_event {
                event_retracted(state, &community_jid, node, item_id, session, cancelled).await;
            }
            vec![iq_to_xml(build_pubsub_success(iq))]
        }
        Ok(false) => {
            // A conditional delete removes nothing when the item went away
            // or now belongs to someone else: say which.
            let error = match grant {
                RetractGrant::Any => PubSubError::ItemNotFound,
                RetractGrant::IfPublisher(_) | RetractGrant::IfUnchanged(_) => {
                    match stored_item(state, &community_jid, node, item_id).await {
                        Ok(Some(_)) => PubSubError::Forbidden,
                        Ok(None) => PubSubError::ItemNotFound,
                        Err(error) => error,
                    }
                }
            };
            vec![iq_to_xml(build_pubsub_error(iq, error))]
        }
        Err(error) => {
            warn!(node, item_id, error = %error, "Failed to retract community item");
            vec![iq_to_xml(build_pubsub_error(
                iq,
                PubSubError::InternalServerError,
            ))]
        }
    }
}

/// A calendar item was retracted: for an event (not a reply) record the
/// cancellation and settle its dedicated room ([`MeetingRooms::retracted`]),
/// then tell the calendar's subscribers. The room is settled first, so that
/// nobody who learns the id is free publishes it while the old event's room
/// is still live under it.
async fn event_retracted(
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    item_id: &str,
    session: Option<&Session>,
    cancelled: Option<StoredItem>,
) {
    if !is_rsvp_item_id(item_id) {
        if let Some(meetings) = MeetingRooms::of(state, community_jid) {
            let sender = session.and_then(|session| session_bare_jid(session).ok());
            meetings
                .retracted(item_id, sender.as_ref(), cancelled.as_ref())
                .await;
        }
    }
    pubsub_fanout::fan_out_service_retract(
        state,
        pubsub_fanout::FanOutRetractRequest {
            owner: community_jid,
            node,
            item_id,
        },
        true,
    )
    .await;
}

/// How a retraction the sender is allowed may delete the item.
enum RetractGrant {
    /// A community owner deletes whatever is stored.
    Any,
    /// Delete only while `publisher` still published the item, checked in
    /// the same statement as the delete: the sender's own item, or the event
    /// of the organiser whose room the sender administers. The item read for
    /// the authorization may be cancelled and created again by someone else
    /// before the delete.
    IfPublisher(BareJid),
    /// Delete only while the item is still exactly as read, checked in the
    /// same statement as the delete: a grant decided on the event's content
    /// (its room, #3612). The organiser's move of the event to another room,
    /// or a new event under the same id, is not deleted.
    IfUnchanged(StoredItem),
}

/// Whether the sender may retract the feed item `item_id`: a community owner
/// retracts any post, a member their own.
async fn authorize_feed_retract(
    state: &WebSocketState,
    session: Option<&Session>,
    community_jid: &BareJid,
    node: &str,
    item_id: &str,
) -> Result<RetractGrant, PubSubError> {
    let is_owner = spaces_node_mutation_allowed(
        state,
        session.map(ResolvedPrincipal::from_authenticated_session),
        node,
    )
    .await
    .map_err(|error| {
        warn!(node, error = %error, "Failed to authorize community owner retract");
        PubSubError::InternalServerError
    })?;
    if is_owner {
        return Ok(RetractGrant::Any);
    }
    let member = community_member_publisher(state, session, community_jid, node)
        .await
        .map_err(|error| {
            warn!(node, error = %error, "Failed to authorize community member retract");
            PubSubError::InternalServerError
        })?
        .ok_or(PubSubError::Forbidden)?;
    match stored_item(state, community_jid, node, item_id).await? {
        Some(stored) if stored.publisher.as_ref() == Some(&member) => {
            Ok(RetractGrant::IfPublisher(member))
        }
        Some(_) => Err(PubSubError::Forbidden),
        None => Err(PubSubError::ItemNotFound),
    }
}

/// Whether the sender may cancel the calendar event `item_id` (#2932): a
/// community owner cancels any event; a member the events they organise and
/// the events whose room they own or administer (#3612). Reply items, and
/// events stored before organisers were recorded, carry no publisher; only
/// an owner retracts one.
async fn authorize_event_retract(
    state: &WebSocketState,
    session: Option<&Session>,
    community_jid: &BareJid,
    node: &str,
    item_id: &str,
) -> Result<RetractGrant, PubSubError> {
    let Some(session) = session else {
        return Err(PubSubError::Forbidden);
    };
    let sender = session_bare_jid(session).map_err(|_| {
        warn!(node, "Invalid session JID for a calendar event retract");
        PubSubError::InternalServerError
    })?;
    if is_calendar_owner(state, community_jid, &sender).await {
        return Ok(RetractGrant::Any);
    }
    community_member_publisher(state, Some(session), community_jid, node)
        .await
        .map_err(|error| {
            warn!(node, error = %error, "Failed to authorize community member retract");
            PubSubError::InternalServerError
        })?
        .ok_or(PubSubError::Forbidden)?;
    let Some(stored) = stored_item(state, community_jid, node, item_id).await? else {
        return Err(PubSubError::ItemNotFound);
    };
    if stored.publisher.as_ref() == Some(&sender) {
        return Ok(RetractGrant::IfPublisher(sender));
    }
    // An event stored before organisers were recorded has no publisher, so
    // anyone may have set its room: only a community owner cancels it.
    if stored.publisher.is_none() {
        return Err(PubSubError::Forbidden);
    }
    if !is_rsvp_item_id(item_id)
        && administers_event_room(state, &stored.to_pubsub_item(), &sender).await?
    {
        return Ok(RetractGrant::IfUnchanged(stored));
    }
    Err(PubSubError::Forbidden)
}

/// The item `item_id` as the community node `node` stores it, if any.
async fn stored_item(
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    item_id: &str,
) -> Result<Option<StoredItem>, PubSubError> {
    crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid)
        .get_items(community_jid, node, None, &[item_id.to_owned()])
        .await
        .map(|items| items.into_iter().next())
        .map_err(|error| {
            warn!(node, item_id, error = %error, "Failed to read the community item to retract");
            PubSubError::InternalServerError
        })
}
