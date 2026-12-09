//! A Space's links: items naming a room on another server
//! (docs/planning/remote-rooms-in-spaces.md, ADR-0020 D4).
//!
//! XEP-0503 lets a Space list children hosted on any service. A room of this
//! tenant's MUC service is *placed* in a Space ([`super::handle_spaces_publish`]);
//! a room anywhere else is *linked*. A link is a XEP-0402 `<conference/>`
//! item and nothing more: it grants nothing in the room, moves nothing, and
//! is changed on the Space's authority alone. Members join the room as any
//! room, decided by its host; readers at other servers are not told of it
//! ([`crate::server::routes::websocket::s2s_spaces::bookmarked_room`]).

use super::{
    build_pubsub_error, build_pubsub_publish_result, warn, BareJid, PubSubError, PubSubItem,
    WebSocketState,
};
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::s2s_accounts::admits_domain;
use minidom::Element;
use waddle_xmpp::xep::xep0402::{
    build_bookmark_item, parse_bookmark, parse_bookmark_item_id, Bookmark,
};
use waddle_xmpp::xep::xep0503::SpaceImage;

/// The most links one Space holds. Space nodes keep any number of items, and
/// every read, notification and deletion of a Space walks all of them.
pub(super) const MAX_SPACE_LINKS: usize = 100;

/// The longest name a link keeps, in characters; a longer one is cut.
const MAX_LINK_NAME_CHARS: usize = 100;

/// Whether the Space item `id` is the canonical JID of a room off
/// `muc_domain`, this tenant's MUC service: a link, when it is no image of
/// the Space. A non-canonical id is left to the placement rules, which
/// refuse it.
pub(super) fn is_link_id(id: &str, muc_domain: &str) -> bool {
    SpaceImage::from_item_id(id).is_none()
        && parse_bookmark_item_id(id).is_ok_and(|room| room.domain().as_str() != muc_domain)
}

/// Publish the link `item_id` with `payload` to the Space `node` of the
/// Spaces service `spaces_jid`, for a publisher the caller has found may
/// change the Space.
///
/// Refused with `bad-request` and `invalid-payload` when the id is not a
/// canonical room JID or the payload no `<conference/>` for it, and with
/// `not-acceptable` when the room is at a domain any tenant of this process
/// serves, when this server does not federate with its domain, or when the
/// Space already holds [`MAX_SPACE_LINKS`] other links. What is stored is a
/// `<conference/>` with the room's name alone: a Space hands its members no
/// password, nick or extension, and joins nobody.
pub(super) async fn publish_space_link(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    spaces_jid: &BareJid,
    muc_domain: &str,
    node: &str,
    item_id: &str,
    payload: &Element,
) -> Vec<xmpp_parsers::iq::Iq> {
    let Ok(bookmark) = parse_bookmark(item_id, payload) else {
        return vec![build_pubsub_error(iq, PubSubError::InvalidPayload)];
    };
    let room = bookmark.jid;
    if room.node().is_none() {
        return vec![build_pubsub_error(iq, PubSubError::InvalidPayload)];
    }
    if state.tenant_of(&room).is_some() || !admits_domain(state, room.domain()) {
        return vec![build_pubsub_error(iq, PubSubError::NotAcceptable)];
    }
    let pubsub =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, spaces_jid);
    let items = match pubsub.get_items(spaces_jid, node, None, &[]).await {
        Ok(items) => items,
        Err(error) => {
            warn!(node, error = %error, "Failed to count a Space's links before a publish");
            return vec![build_pubsub_error(iq, PubSubError::InternalServerError)];
        }
    };
    let others = items
        .iter()
        .filter(|stored| stored.id != item_id && is_link_id(&stored.id, muc_domain))
        .count();
    if others >= MAX_SPACE_LINKS {
        return vec![build_pubsub_error(iq, PubSubError::NotAcceptable)];
    }

    let mut stored = Bookmark::new(room);
    if let Some(name) = bookmark
        .name
        .map(|name| {
            name.trim()
                .chars()
                .take(MAX_LINK_NAME_CHARS)
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
    {
        stored = stored.with_name(name);
    }
    let item: PubSubItem = build_bookmark_item(&stored);
    match pubsub
        .publish_item(spaces_jid, node, &item, None, false)
        .await
    {
        Ok(result) => {
            pubsub_fanout::fan_out_publish(
                state,
                pubsub_fanout::FanOutRequest {
                    owner: spaces_jid,
                    node,
                    published_item: &item,
                    item_id: &result.item_id,
                    publisher: None,
                    is_pep: false,
                },
            )
            .await;
            vec![build_pubsub_publish_result(iq, node, &result.item_id)]
        }
        Err(error) => {
            warn!(node, error = %error, "Failed to publish a Space link");
            vec![build_pubsub_error(iq, PubSubError::InternalServerError)]
        }
    }
}
