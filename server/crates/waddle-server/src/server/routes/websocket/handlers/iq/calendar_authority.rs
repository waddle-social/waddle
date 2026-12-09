//! Who may change a community calendar event, beyond its organiser.
//!
//! - **Community owners** change any event (#2932). They are the accounts
//!   the admin console admits, [`crate::admin::is_tenant_community_owner`]:
//!   the same check the clients' owner probe ends in, so a client offers
//!   Edit and Cancel to exactly the accounts the server lets through (#3613).
//! - **Owners and admins of an event's room** cancel it (#3612). The room is
//!   the one the event names (`<workspace room=…/>`), and its owners and
//!   admins are those the room's own affiliation list names, the event
//!   planning "organizer" standing. Only the organiser or a community owner
//!   sets an event's room, so a member who names another room only lets
//!   that room's admins cancel the member's own event.

use jid::BareJid;
use waddle_xmpp::pubsub::{PubSubError, PubSubItem};
use waddle_xmpp::Affiliation;

use super::{get_room_actor_result, warn, WebSocketState};

/// Whether `account` is an owner of the community whose calendar service is
/// `community_jid`.
pub(super) async fn is_calendar_owner(
    state: &WebSocketState,
    community_jid: &BareJid,
    account: &BareJid,
) -> bool {
    let app_state = &state.deps.app_state;
    let Some(tenant) = app_state.tenant_resolver.tenant_for_jid(community_jid) else {
        return false;
    };
    let scope = app_state.tenant_scope(&tenant);
    crate::admin::is_tenant_community_owner(app_state, &scope, account).await
}

/// Whether `account` is an owner or admin of the room the stored calendar
/// item `stored` names as its event's room. `false` when it names none.
pub(super) async fn administers_event_room(
    state: &WebSocketState,
    stored: &PubSubItem,
    account: &BareJid,
) -> Result<bool, PubSubError> {
    let Some(room) = event_room(stored) else {
        return Ok(false);
    };
    let actor = match get_room_actor_result(state, &room).await {
        Ok(Some(actor)) => actor,
        Ok(None) => return Ok(false),
        Err(cause) => {
            warn!(%room, %cause, "Event room lookup failed");
            return Err(PubSubError::InternalServerError);
        }
    };
    let affiliation = super::event_planning_access::room_affiliation(&actor, account)
        .await
        .map_err(|()| PubSubError::InternalServerError)?;
    Ok(matches!(
        affiliation,
        Affiliation::Owner | Affiliation::Admin
    ))
}

/// The room a stored calendar item's event names, if any.
fn event_room(stored: &PubSubItem) -> Option<BareJid> {
    let item_id = stored.id.as_deref()?;
    let payload = stored.payload.as_ref()?;
    waddle_xmpp_core::xcal::parse_vcalendar_event(item_id, payload)?.workspace_room
}
