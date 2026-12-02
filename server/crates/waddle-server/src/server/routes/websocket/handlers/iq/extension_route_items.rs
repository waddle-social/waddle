use super::permissions::channel_permission_allowed;
use super::{
    build_pubsub_error, build_pubsub_items_result, iq_to_xml, managed_channel_permission_allowed,
    warn, BareJid, CheckPermission, Object, ObjectType, Permission, PubSubError, Subject,
    WebSocketState,
};
use crate::server::routes::websocket::ResolvedPrincipal;
use crate::server::tenant_extensions::TenantExtensionRuntime;
use std::sync::Arc;
use waddle_xmpp::identity::CanonicalBareJid;

/// The room an extension route node names, from the first route whose
/// pattern the node matches. `Some(Err(()))` when that room segment is not a
/// canonical bare JID: the checks below run on the parsed room while the
/// affiliation is written to the node as named, so a spelling the `jid`
/// parser would fold (`Room@muc.example.com`) must not stand for the room.
fn extension_route_room_for_node(
    runtime: &TenantExtensionRuntime,
    node: &str,
) -> Option<Result<BareJid, ()>> {
    runtime
        .manager()
        .route_descriptors()
        .iter()
        .find_map(|route| {
            extension_route_placeholder_value(route.state_node.as_str(), node, "room")
        })
        .map(|room| {
            CanonicalBareJid::parse_exact(&room)
                .map(CanonicalBareJid::into_bare_jid)
                .map_err(|_| ())
        })
}

fn extension_route_placeholder_value(
    pattern: &str,
    candidate: &str,
    placeholder: &str,
) -> Option<String> {
    let pattern_parts: Vec<_> = pattern.split(':').collect();
    let candidate_parts: Vec<_> = candidate.split(':').collect();
    if pattern_parts.len() != candidate_parts.len() {
        return None;
    }
    let placeholder = format!("{{{placeholder}}}");
    let mut value = None;
    for (pattern_part, candidate_part) in pattern_parts.iter().zip(candidate_parts) {
        if *pattern_part == placeholder {
            if candidate_part.is_empty() {
                return None;
            }
            value = Some(candidate_part.to_string());
            continue;
        }
        if *pattern_part != candidate_part {
            return None;
        }
    }
    value
}

/// What a room-bound extension route node allows an account, decided from
/// the room's current right and never from the node's PubSub affiliations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtensionRouteAccess {
    /// The node is not bound to a room; PubSub's own rules apply.
    NotRoomBound,
    Allowed,
    Denied,
}

/// The room behind a room-bound extension route node, resolved once for a
/// request or a fan-out and then asked for each account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExtensionRouteRoom {
    /// The node is not bound to a room; PubSub's own rules apply.
    NotRoomBound,
    /// The node is bound to a room that serves it nothing: a room an
    /// enrolled host-grant scope manages, a room whose management cannot be
    /// told now, a room of another service, or a room segment that is not
    /// the canonical text of a room.
    Denied,
    /// The node is bound to the unmanaged room whose channel is this.
    Room {
        room_jid: BareJid,
        channel_id: String,
    },
}

/// Whose extensions service an address is.
enum RouteOwner {
    /// No tenant's extensions service.
    NotExtensions,
    /// The extensions service of a tenant that runs no extensions now.
    NoRuntime,
    /// The extensions service of the tenant running this runtime.
    Runtime(Arc<TenantExtensionRuntime>),
}

fn route_owner(state: &WebSocketState, owner: &BareJid) -> RouteOwner {
    let Some(tenant) = state
        .tenant_for_address(owner)
        .filter(|tenant| tenant.services().extensions == owner.as_str())
    else {
        return RouteOwner::NotExtensions;
    };
    match state.extension_runtime(&tenant) {
        Some(runtime) => RouteOwner::Runtime(runtime),
        None => RouteOwner::NoRuntime,
    }
}

/// The room behind the node `node` of the extensions service `owner`,
/// decided by the routes of the runtime of the tenant `owner` belongs to.
/// A node of a tenant's extensions service is never read through another
/// tenant's routes, and one of a tenant that runs no extensions serves
/// nothing.
pub(crate) async fn extension_route_room(
    state: &WebSocketState,
    owner: &BareJid,
    node: &str,
) -> ExtensionRouteRoom {
    let runtime = match route_owner(state, owner) {
        RouteOwner::NotExtensions => return ExtensionRouteRoom::NotRoomBound,
        RouteOwner::NoRuntime => return ExtensionRouteRoom::Denied,
        RouteOwner::Runtime(runtime) => runtime,
    };
    let room_jid = match extension_route_room_for_node(&runtime, node) {
        None => return ExtensionRouteRoom::NotRoomBound,
        Some(Err(())) => return ExtensionRouteRoom::Denied,
        Some(Ok(room_jid)) => room_jid,
    };
    if !runtime.serves_room(&room_jid) {
        return ExtensionRouteRoom::Denied;
    }
    let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(&room_jid) else {
        return ExtensionRouteRoom::Denied;
    };
    match host_grant_room_serves_extensions(state, &room_jid).await {
        Ok(true) => ExtensionRouteRoom::Room {
            room_jid,
            channel_id,
        },
        Ok(false) | Err(()) => ExtensionRouteRoom::Denied,
    }
}

/// The room right behind a room-bound extension route node of the
/// extensions service `owner`.
///
/// Reading a room's extension state hands the reader a PubSub `member`
/// affiliation on the node, and that row outlives a later ban. Every use of
/// the node that an affiliation would otherwise decide (subscribe, event
/// fan-out, publish) is therefore decided by the room as it stands: the
/// account must not be a channel outcast and must hold `permission` on the
/// channel. A room an enrolled host-grant scope manages serves no extension
/// state, so every account is denied there, as it is when the room cannot
/// be read.
pub(crate) async fn extension_route_room_access(
    state: &WebSocketState,
    owner: &BareJid,
    node: &str,
    account: &BareJid,
    permission: Permission,
) -> ExtensionRouteAccess {
    let room = extension_route_room(state, owner, node).await;
    extension_route_account_access(state, &room, account, permission).await
}

/// What `room` allows `account`: `permission` on the room's channel and no
/// ban there, for a room that serves extension state.
pub(crate) async fn extension_route_account_access(
    state: &WebSocketState,
    room: &ExtensionRouteRoom,
    account: &BareJid,
    permission: Permission,
) -> ExtensionRouteAccess {
    let (room_jid, channel_id) = match room {
        ExtensionRouteRoom::NotRoomBound => return ExtensionRouteAccess::NotRoomBound,
        ExtensionRouteRoom::Denied => return ExtensionRouteAccess::Denied,
        ExtensionRouteRoom::Room {
            room_jid,
            channel_id,
        } => (room_jid, channel_id),
    };
    let subject = Subject::user(account.to_string());
    let outcast = match state.deps.app_state.room_permissions(room_jid) {
        Ok(permissions) => {
            permissions
                .check(CheckPermission {
                    subject: subject.clone(),
                    permission: Permission::Custom("outcast".into()),
                    object: Object::new(ObjectType::Channel, channel_id.clone()),
                })
                .await
        }
        Err(error) => Err(error),
    };
    match outcast {
        Ok(response) if !response.allowed => {}
        Ok(_) => return ExtensionRouteAccess::Denied,
        Err(error) => {
            warn!(error = %error, "Failed to check extension route outcast state");
            return ExtensionRouteAccess::Denied;
        }
    }
    match crate::server::extension_commands::pubsub::managed_channel_permission_allowed(
        &state.deps.app_state,
        &subject,
        room_jid,
        permission,
    )
    .await
    {
        Ok(true) => ExtensionRouteAccess::Allowed,
        Ok(false) => ExtensionRouteAccess::Denied,
        Err(error) => {
            warn!(error = %error, "Failed to authorize extension route access");
            ExtensionRouteAccess::Denied
        }
    }
}

/// Whether a room serves extension route state: a room that an enrolled
/// host-grant scope manages does not (`Ok(false)`), and `Err` when that
/// cannot be told. Decided from the replica's enrolled set alone.
async fn host_grant_room_serves_extensions(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<bool, ()> {
    use crate::permissions::host_grant::Enrollment;
    match state
        .deps
        .app_state
        .host_grants
        .room_enrollment(room_jid)
        .await
    {
        Enrollment::Unmanaged => Ok(true),
        Enrollment::Enrolled => Ok(false),
        Enrollment::Undecided => Err(()),
    }
}

pub(super) struct PubSubItemsRead<'a> {
    pub(super) target_jid: &'a BareJid,
    pub(super) requester_jid: &'a BareJid,
    pub(super) node: &'a str,
    pub(super) max_items: Option<u32>,
    pub(super) item_ids: &'a [String],
}

pub(super) async fn handle_extension_route_items(
    iq: &xmpp_parsers::iq::Iq,
    state: &WebSocketState,
    muc_domain: &str,
    principal: Option<ResolvedPrincipal<'_>>,
    request: PubSubItemsRead<'_>,
) -> Vec<String> {
    let node = request.node;
    let RouteOwner::Runtime(runtime) = route_owner(state, request.target_jid) else {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))];
    };
    let room_jid = match extension_route_room_for_node(&runtime, node) {
        Some(Ok(room_jid)) => room_jid,
        Some(Err(())) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::InvalidJid))],
        None => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))],
    };
    if room_jid.domain().as_str() != muc_domain || !runtime.serves_room(&room_jid) {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::InvalidJid))];
    }
    if waddle_xmpp::parse_managed_room_jid(&room_jid).is_none() {
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::InvalidJid))];
    }
    // A room an enrolled host-grant scope manages serves no extension
    // state: the read below would hand the reader a PubSub affiliation the
    // canonical grants know nothing about.
    match host_grant_room_serves_extensions(state, &room_jid).await {
        Ok(true) => {}
        Ok(false) | Err(()) => {
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))]
        }
    }
    match channel_permission_allowed(
        state,
        principal,
        &room_jid,
        Permission::Custom("outcast".into()),
    )
    .await
    {
        Ok(true) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))],
        Ok(false) => {}
        Err(error) => {
            warn!(node, error = %error, "Failed to check extension route outcast state");
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
        }
    }
    match managed_channel_permission_allowed(state, principal, &room_jid, Permission::View).await {
        Ok(true) => {}
        Ok(false) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))],
        Err(error) => {
            warn!(node, error = %error, "Failed to authorize extension route read");
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
        }
    }
    match crate::server::routes::websocket::handlers::tenant_stores::pubsub(
        state,
        request.target_jid,
    )
    .get_node(request.target_jid, request.node)
    .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return vec![iq_to_xml(build_pubsub_items_result(iq, node, &[]))],
        Err(error) => {
            warn!(node, error = %error, "Failed to retrieve extension route PubSub node");
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))];
        }
    }
    if let Err(error) =
        crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, request.target_jid)
            .set_affiliation(
                request.target_jid,
                request.node,
                request.requester_jid,
                waddle_xmpp::pubsub::Affiliation::Member,
            )
            .await
    {
        warn!(node, error = %error, "Failed to sync extension route PubSub affiliation");
        return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
    }
    match crate::pubsub_authz::can_subscribe(
        &crate::server::routes::websocket::handlers::tenant_stores::pubsub(
            state,
            request.target_jid,
        ),
        request.target_jid,
        request.node,
        request.requester_jid,
        false,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))],
        Err(error) => {
            warn!(node, error = %error, "Failed to authorize extension route PubSub access");
            return vec![iq_to_xml(build_pubsub_error(iq, PubSubError::Forbidden))];
        }
    }
    match crate::server::routes::websocket::handlers::tenant_stores::pubsub(
        state,
        request.target_jid,
    )
    .get_items(
        request.target_jid,
        request.node,
        request.max_items,
        request.item_ids,
    )
    .await
    {
        Ok(stored_items) => {
            let items: Vec<_> = stored_items
                .iter()
                .map(|item| item.to_pubsub_item())
                .collect();
            vec![iq_to_xml(build_pubsub_items_result(iq, node, &items))]
        }
        Err(error) => {
            warn!(node, error = %error, "Failed to retrieve extension route PubSub items");
            vec![iq_to_xml(build_pubsub_error(iq, PubSubError::NodeNotFound))]
        }
    }
}
