use super::calendar_authority::{administers_event_room, is_calendar_owner};
use super::community_publish::community_member_publisher;
use super::community_rsvp::is_rsvp_item_id;
use super::session_jid::session_bare_jid;
use super::{
    build_pubsub_error, build_pubsub_success, iq_to_xml, spaces_node_mutation_allowed, warn,
    BareJid, PubSubError, PubSubItem, Session, WebSocketState,
};
use crate::server::routes::websocket::ResolvedPrincipal;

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
    let deleted = match &grant {
        RetractGrant::Any => store.retract_item(&community_jid, node, item_id).await,
        RetractGrant::IfPublisher(publisher) => {
            store
                .retract_item_if_publisher(&community_jid, node, item_id, publisher)
                .await
        }
    };
    match deleted {
        Ok(true) => vec![iq_to_xml(build_pubsub_success(iq))],
        Ok(false) => {
            // A conditional delete removes nothing when the item went away
            // or now belongs to someone else: say which.
            let error = match grant {
                RetractGrant::Any => PubSubError::ItemNotFound,
                RetractGrant::IfPublisher(_) => {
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
    let Some(organiser) = stored.publisher.clone() else {
        return Err(PubSubError::Forbidden);
    };
    if !is_rsvp_item_id(item_id) && administers_event_room(state, &stored, &sender).await? {
        return Ok(RetractGrant::IfPublisher(organiser));
    }
    Err(PubSubError::Forbidden)
}

/// The item `item_id` as the community node `node` stores it, if any.
async fn stored_item(
    state: &WebSocketState,
    community_jid: &BareJid,
    node: &str,
    item_id: &str,
) -> Result<Option<PubSubItem>, PubSubError> {
    crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, community_jid)
        .get_items(community_jid, node, None, &[item_id.to_owned()])
        .await
        .map(|items| {
            items
                .first()
                .map(waddle_xmpp::pubsub::StoredItem::to_pubsub_item)
        })
        .map_err(|error| {
            warn!(node, item_id, error = %error, "Failed to read the community item to retract");
            PubSubError::InternalServerError
        })
}
