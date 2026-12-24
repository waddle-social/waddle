use super::{
    debug, get_room_actor, get_xmpp_channel, warn, Affiliation, BareJid, CheckPermission, Element,
    GetSnapshot, Object, ObjectType, Permission, Subject, WebSocketState, XmppChannelRecord,
    DEPLOYMENT_SERVER_ID,
};
use crate::permissions::host_grant::{PrincipalEvidence, PrincipalWitness};
use crate::permissions::{
    ListRelations, ListSubjects, PermissionError, Relation, SubjectType, Tuple,
};
use crate::server::routes::websocket::room_standing::{
    room_standing, trusted_visitor, RoomStanding, VoidStanding,
};
use crate::server::routes::websocket::ResolvedPrincipal;

/// What `account` is to a decision its request reaches with `evidence`,
/// under the account domain of the tenant that hosts `host` (a room or a
/// Space service of it) and the S2S snapshot the replica runs (ADR-0020 D1
/// and D8, ADR-0021). `None` for a host at no tenant this process serves,
/// and when that account domain is not canonical, which decides nothing:
/// callers fail closed.
pub(crate) fn principal_witness(
    state: &WebSocketState,
    host: &BareJid,
    account: &BareJid,
    evidence: &PrincipalEvidence,
) -> Option<PrincipalWitness> {
    let domain = waddle_xmpp::identity::CanonicalDomain::parse_canonical(
        state.tenant_of(host)?.account_domain().as_str(),
    )
    .ok()?;
    Some(
        state
            .deps
            .app_state
            .grant_principals(domain)
            .witness(account, evidence),
    )
}

/// A managed channel's entry decision for one account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManagedChannelAffiliation {
    /// The affiliation the account enters with; `None` when it holds none.
    pub(crate) affiliation: Option<Affiliation>,
    /// Why the owner or admin standing the account holds does not count.
    /// Such an account may not enter, in an open room either.
    pub(crate) void: Option<VoidStanding>,
    /// Whether the room requires membership.
    pub(crate) members_only: bool,
}

/// A managed channel's entry decision for `user_jid`.
///
/// The account is decided on `evidence`, how its request reached the room:
/// no stream for a session of this deployment, the inbound S2S stream for a
/// remote principal. A remote principal's entry never repairs the
/// permission graph, and the room honours the affiliation its legacy stores
/// give it as [`room_standing`] says.
pub(crate) async fn resolve_managed_channel_admission(
    state: &WebSocketState,
    user_jid: &BareJid,
    evidence: &PrincipalEvidence,
    room_jid: &BareJid,
    channel: &XmppChannelRecord,
    members_only: bool,
    allow_repairs: bool,
) -> Result<ManagedChannelAffiliation, ()> {
    room_is_decidable(state, room_jid).await?;
    let visitor = trusted_visitor(state, room_jid, user_jid).is_some();
    let remote = visitor || matches!(evidence, PrincipalEvidence::Stream(_));
    // An event's dedicated room has its community's owners as owners. They
    // hold no tuple for it: the standing is decided here, on every entry, so
    // an account that stops being a community owner loses the room at once.
    if channel.is_meeting() && !remote && owns_room_community(state, room_jid, user_jid).await {
        return Ok(ManagedChannelAffiliation {
            affiliation: Some(Affiliation::Owner),
            void: None,
            members_only,
        });
    }
    let LegacyStanding {
        affiliation,
        by_deployment_role,
    } = resolve_legacy_channel_affiliation(
        state,
        user_jid,
        room_jid,
        &channel.id,
        members_only,
        allow_repairs && !remote,
    )
    .await?;
    let standing = if visitor && by_deployment_role {
        RoomStanding::Counts(None)
    } else {
        match room_standing(state, room_jid, user_jid, evidence, affiliation).await {
            RoomStanding::Void(_) if by_deployment_role => RoomStanding::Counts(None),
            standing => standing,
        }
    };
    Ok(ManagedChannelAffiliation {
        affiliation: standing.affiliation(),
        void: match standing {
            RoomStanding::Counts(_) => None,
            RoomStanding::Void(reason) => Some(reason),
        },
        members_only,
    })
}

/// Whether `account` is an owner of the community whose MUC service runs
/// `room_jid`: the accounts that may change any of its calendar's events.
async fn owns_room_community(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
) -> bool {
    let app_state = &state.deps.app_state;
    let Some(tenant) = app_state
        .tenant_resolver
        .tenant_for_muc_domain(room_jid.domain().as_str())
    else {
        return false;
    };
    let scope = app_state.tenant_scope(&tenant);
    crate::admin::is_tenant_community_owner(app_state, &scope, account).await
}

/// The affiliation `account` enters the managed channel `channel` with, read
/// from the permission store without the room: the standing a join would
/// give it, whether or not the room is open. Read-only; it never repairs
/// the permission graph.
pub(crate) async fn managed_channel_standing(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
    channel: &XmppChannelRecord,
    members_only: bool,
) -> Result<Option<Affiliation>, ()> {
    resolve_managed_channel_admission(
        state,
        account,
        &PrincipalEvidence::NoStream,
        room_jid,
        channel,
        members_only,
        false,
    )
    .await
    .map(|standing| standing.affiliation)
}

/// `Err` when the gate cannot decide whether a scope manages the room,
/// which fails the caller closed.
async fn room_is_decidable(state: &WebSocketState, room_jid: &BareJid) -> Result<(), ()> {
    use crate::permissions::host_grant::RoomGate;
    match state.deps.app_state.host_grants.room(room_jid).await {
        RoomGate::Unmanaged => Ok(()),
        RoomGate::Unavailable => Err(()),
    }
}

/// What the legacy stores give an account in a managed channel.
struct LegacyStanding {
    affiliation: Option<Affiliation>,
    /// The account is an owner or admin through its role in the deployment,
    /// which nobody granted it in this room. Where that does not count, the
    /// account holds no standing here, and enters as anybody may: it is not
    /// the holder of a void one.
    by_deployment_role: bool,
}

impl LegacyStanding {
    fn in_the_room(affiliation: Option<Affiliation>) -> Self {
        Self {
            affiliation,
            by_deployment_role: false,
        }
    }

    fn of_the_deployment(affiliation: Affiliation) -> Self {
        Self {
            affiliation: Some(affiliation),
            by_deployment_role: true,
        }
    }
}

async fn resolve_legacy_channel_affiliation(
    state: &WebSocketState,
    user_jid: &BareJid,
    room_jid: &BareJid,
    channel_id: &str,
    members_only: bool,
    allow_repairs: bool,
) -> Result<LegacyStanding, ()> {
    let object = Object::new(ObjectType::Channel, channel_id);
    let subject = Subject::user(user_jid.to_string());
    if let Some(affiliation) =
        direct_channel_affiliation(state, room_jid, object.clone(), subject.clone()).await?
    {
        return Ok(LegacyStanding::in_the_room(Some(affiliation)));
    }

    if !members_only {
        let server = Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID);
        if check_deployment_permission(state, server.clone(), subject.clone(), Permission::Owner)
            .await?
        {
            return Ok(LegacyStanding::of_the_deployment(Affiliation::Owner));
        }
        if check_deployment_permission(state, server.clone(), subject.clone(), Permission::Admin)
            .await?
        {
            return Ok(LegacyStanding::of_the_deployment(Affiliation::Admin));
        }
        if check_deployment_permission(state, server, subject.clone(), Permission::Member).await? {
            return Ok(LegacyStanding::in_the_room(Some(Affiliation::None)));
        }
    }

    if check_channel_permission(
        state,
        room_jid,
        object.clone(),
        subject.clone(),
        Permission::Read,
    )
    .await?
    {
        return Ok(LegacyStanding::in_the_room(read_access_affiliation(
            members_only,
        )));
    }

    // The parent-tuple repair below issues `WriteTuple`/`DeleteTuple`
    // effects. Join admission opts in (`allow_repairs = true`) so a channel
    // missing its Space parent regains it on the way into the room. The
    // read-only MAM archive gate opts out: an archive query must not
    // mutate the permission graph. A member whose Space-inherited read
    // access hinges on a broken parent tuple is denied here until their
    // next join repairs it; explicit channel affiliations (resolved by
    // `direct_channel_affiliation` above) are unaffected.
    if allow_repairs {
        restore_space_parent_tuples_for_room(state, room_jid, channel_id).await?;
        if check_channel_permission(state, room_jid, object, subject, Permission::Read).await? {
            return Ok(LegacyStanding::in_the_room(read_access_affiliation(
                members_only,
            )));
        }
    }
    Ok(LegacyStanding::in_the_room(None))
}

/// XEP-0313 §5.1 archive-access decision for a MUC room MAM query.
pub enum RoomArchiveAccess {
    Allowed,
    Denied,
    Error,
}

/// XEP-0313 §5.1: "A MUC archive MUST check that the user requesting the
/// archive has the right to enter it at the time of the query and only
/// allow access if so." The decision mirrors join admission: members-only
/// rooms require at least Member affiliation, open rooms admit any
/// non-outcast. An unmanaged room without a live actor has no admission
/// data, so it fails closed.
///
/// `channel` is the managed-channel row for `room_jid` (or `None` for an
/// unmanaged room), resolved once by the caller and shared with
/// `group_dm_archive_visibility` so a single MAM query does not fetch the
/// same row twice.
pub async fn resolve_muc_room_archive_access(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: Option<&BareJid>,
    channel: Option<&XmppChannelRecord>,
) -> RoomArchiveAccess {
    resolve_muc_room_archive_access_as(
        state,
        room_jid,
        requester,
        &PrincipalEvidence::NoStream,
        channel,
    )
    .await
}

/// [`resolve_muc_room_archive_access`] for a requester whose query reached
/// the room with `evidence`. A remote principal whose domain is not
/// admitted is denied whatever the room holds for it, and an owner or admin
/// standing a room no scope manages gives it counts only as the effect
/// boundary honours it (ADR-0020 D1 and D8).
pub async fn resolve_muc_room_archive_access_as(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: Option<&BareJid>,
    evidence: &PrincipalEvidence,
    channel: Option<&XmppChannelRecord>,
) -> RoomArchiveAccess {
    let Some(requester) = requester else {
        return RoomArchiveAccess::Denied;
    };
    let remote = matches!(evidence, PrincipalEvidence::Stream(_));
    if remote
        && !principal_witness(state, room_jid, requester, evidence)
            .is_some_and(|witness| witness.grants_honoured())
    {
        return RoomArchiveAccess::Denied;
    }

    if room_is_decidable(state, room_jid).await.is_err() {
        return RoomArchiveAccess::Error;
    }

    let snapshot = match get_room_actor(state, room_jid).await {
        Some(actor) => match actor.ask(GetSnapshot).await {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                warn!(
                    room = %room_jid,
                    requester = %requester,
                    error = ?error,
                    "Failed to snapshot room for MAM access gate"
                );
                return RoomArchiveAccess::Error;
            }
        },
        None => None,
    };

    if let Some(channel) = channel {
        // Same precedence as join admission: a live actor's config wins
        // over a stale channel row.
        let members_only = snapshot
            .as_ref()
            .map(|snapshot| snapshot.room.config.members_only)
            .unwrap_or(channel.members_only);
        return managed_channel_entry_access(
            state,
            room_jid,
            requester,
            evidence,
            channel,
            members_only,
        )
        .await;
    }

    // Unmanaged room (instant room, no channel row). Admission data lives
    // only in the live actor's in-memory affiliation list and config; both
    // are lost when the room is evicted. If no actor is live we cannot
    // authorize the request, so we deliberately fail closed rather than
    // fail open: an instant room reconfigured members-only before eviction
    // would otherwise leak its archive to non-members (the #1093 bypass).
    // Managed channels — the norm in Waddle — always resolve above via the
    // persisted channel row and are unaffected.
    // A remote principal with an owner or admin entry the effect boundary
    // does not honour is refused: the entry contributes nothing, and the
    // actor's own check would count it.
    if remote {
        if let Some(snapshot) = &snapshot {
            let stored = snapshot.room.affiliation(requester);
            if room_standing(state, room_jid, requester, evidence, Some(stored)).await
                != RoomStanding::Counts(Some(stored))
            {
                return RoomArchiveAccess::Denied;
            }
        }
    }
    match snapshot {
        Some(snapshot) if snapshot.room.can_user_join(requester) => RoomArchiveAccess::Allowed,
        Some(_) => {
            debug!(
                room = %room_jid,
                requester = %requester,
                "MAM archive denied: requester may not enter unmanaged room"
            );
            RoomArchiveAccess::Denied
        }
        None => {
            debug!(
                room = %room_jid,
                requester = %requester,
                "MAM archive denied: no live actor for unmanaged room (fail-closed)"
            );
            RoomArchiveAccess::Denied
        }
    }
}

/// Right-to-enter decision for a managed channel, given the room's
/// already-frozen `members_only` setting (a live actor's config wins over
/// the persisted channel row; the caller resolves that precedence once).
///
/// Members-only rooms require at least Member affiliation; open rooms
/// admit any non-outcast, including permission-graph `outcast` bans.
/// Read-only: it never repairs or mutates the permission graph. Shared by
/// the XEP-0313 §5.1 archive gate and the groupchat mention audience so
/// both apply the same entry rule.
pub async fn resolve_managed_channel_entry_access(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: &BareJid,
    channel: &XmppChannelRecord,
    members_only: bool,
) -> RoomArchiveAccess {
    managed_channel_entry_access(
        state,
        room_jid,
        requester,
        &PrincipalEvidence::NoStream,
        channel,
        members_only,
    )
    .await
}

async fn managed_channel_entry_access(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: &BareJid,
    evidence: &PrincipalEvidence,
    channel: &XmppChannelRecord,
    members_only: bool,
) -> RoomArchiveAccess {
    match resolve_managed_channel_admission(
        state,
        requester,
        evidence,
        room_jid,
        channel,
        members_only,
        // Read-only gate: never mutate the permission graph.
        false,
    )
    .await
    {
        Ok(ManagedChannelAffiliation { void: Some(_), .. })
        | Ok(ManagedChannelAffiliation {
            affiliation: Some(Affiliation::Outcast),
            ..
        }) => RoomArchiveAccess::Denied,
        Ok(ManagedChannelAffiliation {
            affiliation: Some(_),
            ..
        }) => RoomArchiveAccess::Allowed,
        Ok(ManagedChannelAffiliation {
            affiliation: None,
            members_only: true,
            ..
        }) => RoomArchiveAccess::Denied,
        Ok(ManagedChannelAffiliation {
            affiliation: None,
            members_only: false,
            ..
        }) => RoomArchiveAccess::Allowed,
        Err(()) => RoomArchiveAccess::Error,
    }
}

/// Whether `requester` may still read a room, decided again after a read
/// of it: `None` for a room whose read keeps its single check, `Some(false)`
/// when the room cannot be decided now.
pub async fn host_grant_read_still_admitted(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: Option<&BareJid>,
) -> Option<bool> {
    host_grant_read_still_admitted_as(state, room_jid, requester, &PrincipalEvidence::NoStream)
        .await
}

/// [`host_grant_read_still_admitted`] for a requester whose read reached
/// the room with `evidence`.
pub async fn host_grant_read_still_admitted_as(
    state: &WebSocketState,
    room_jid: &BareJid,
    requester: Option<&BareJid>,
    _evidence: &PrincipalEvidence,
) -> Option<bool> {
    requester?;
    room_is_decidable(state, room_jid)
        .await
        .err()
        .map(|()| false)
}

async fn direct_channel_affiliation(
    state: &WebSocketState,
    room_jid: &BareJid,
    object: Object,
    subject: Subject,
) -> Result<Option<Affiliation>, ()> {
    let relations = state
        .deps
        .app_state
        .room_permissions(room_jid)
        .map_err(|error| {
            warn!(error = ?error, "No authorization store for managed MUC affiliation relations");
        })?
        .list_relations(ListRelations { subject, object })
        .await
        .map_err(|error| {
            warn!(error = ?error, "Failed to load direct managed MUC affiliation relations");
        })?;

    let affiliation = ["outcast", "owner", "admin", "member"]
        .into_iter()
        .find(|relation| relations.iter().any(|actual| actual.name == *relation))
        .and_then(|relation| match relation {
            "outcast" => Some(Affiliation::Outcast),
            "owner" => Some(Affiliation::Owner),
            "admin" => Some(Affiliation::Admin),
            "member" => Some(Affiliation::Member),
            _ => None,
        });

    Ok(affiliation)
}

fn read_access_affiliation(members_only: bool) -> Option<Affiliation> {
    if members_only {
        None
    } else {
        Some(Affiliation::None)
    }
}

/// Give a channel that has no parent the Space its link names, when that
/// Space lists the channel's bookmark. A channel that already has a parent
/// keeps it, whichever Space the link or a bookmark names: a join is not
/// authority over the channel, and only a placement moves it.
async fn restore_space_parent_tuples_for_room(
    state: &WebSocketState,
    room_jid: &BareJid,
    channel_id: &str,
) -> Result<(), ()> {
    // The parent tuples are the room's tenant's, whose store holds them.
    let Some(tenant) = state.deps.app_state.tenant_key_for_room(room_jid) else {
        return Ok(());
    };
    let permission_actor = &state.deps.app_state.permission_actor;
    let parents = tenant
        .list_subjects(
            permission_actor,
            ListSubjects {
                object: Object::new(ObjectType::Channel, channel_id),
                relation: Relation::new("parent"),
            },
        )
        .await
        .map_err(|error| {
            warn!(
                room = %room_jid,
                channel_id,
                error = ?error,
                "Failed to read channel parents while repairing managed MUC permissions"
            );
        })?;
    if !parents.is_empty() {
        return Ok(());
    }
    let Some(node) = linked_space_node(state, room_jid, channel_id).await? else {
        return Ok(());
    };
    let item_id = room_jid.to_string();
    if !space_node_has_room_bookmark(state, room_jid, channel_id, &node, &item_id).await? {
        return Ok(());
    }
    let tuple = Tuple::new(
        Object::new(ObjectType::Channel, channel_id),
        Relation::new("parent"),
        Subject::userset(SubjectType::Space, &node, ""),
    );
    match tenant.write_tuple(permission_actor, tuple.clone()).await {
        Ok(()) => {}
        // Written by a concurrent repair or placement: not this call's to undo.
        Err(kameo::error::SendError::HandlerError(PermissionError::TupleAlreadyExists)) => {
            return Ok(());
        }
        Err(error) => {
            warn!(
                room = %room_jid,
                channel_id,
                node,
                error = ?error,
                "Failed to repair managed MUC channel parent tuple"
            );
            return Err(());
        }
    }
    if !space_node_has_room_bookmark(state, room_jid, channel_id, &node, &item_id).await? {
        match tenant.delete_tuple(permission_actor, tuple).await {
            Ok(()) | Err(kameo::error::SendError::HandlerError(PermissionError::TupleNotFound)) => {
            }
            Err(error) => {
                warn!(
                    room = %room_jid,
                    channel_id,
                    node,
                    error = ?error,
                    "Failed to clean up stale managed MUC channel parent tuple after revalidation"
                );
                return Err(());
            }
        }
    }

    Ok(())
}

async fn space_node_has_room_bookmark(
    state: &WebSocketState,
    room_jid: &BareJid,
    channel_id: &str,
    node: &str,
    item_id: &str,
) -> Result<bool, ()> {
    let item_filter = [item_id.to_string()];
    let items = state
        .deps
        .protocol
        .pubsub_storage
        .get_items(
            &state.deps.app_state.spaces_jid,
            node,
            Some(1),
            &item_filter,
        )
        .await
        .map_err(|error| {
            warn!(
                room = %room_jid,
                channel_id,
                node,
                error = %error,
                "Failed to load Spaces bookmark while repairing managed MUC permissions"
            );
        })?;
    let Some(item) = items.first() else {
        return Ok(false);
    };
    let Some(payload) = item
        .payload_xml
        .as_ref()
        .and_then(|xml| xml.parse::<Element>().ok())
    else {
        return Ok(false);
    };
    let Ok(bookmark) = waddle_xmpp::xep::xep0402::parse_bookmark(&item.id, &payload) else {
        return Ok(false);
    };
    Ok(bookmark.jid == *room_jid)
}

/// The Space node the channel's link names, on this deployment's Spaces
/// service.
async fn linked_space_node(
    state: &WebSocketState,
    room_jid: &BareJid,
    channel_id: &str,
) -> Result<Option<String>, ()> {
    let link = state
        .deps
        .app_state
        .channel_space_link_store
        .get(room_jid)
        .await
        .map_err(|error| {
            warn!(
                room = %room_jid,
                channel_id,
                error = %error,
                "Failed to read channel-space projection while repairing managed MUC permissions"
            );
        })?;
    let Some(link) = link else {
        return Ok(None);
    };
    if link.space_jid.domain() != state.deps.app_state.spaces_jid.domain() {
        warn!(
            room = %room_jid,
            channel_id,
            linked_space = %link.space_jid,
            spaces = %state.deps.app_state.spaces_jid,
            "Refusing to repair managed MUC Space parent from a different Spaces service"
        );
        return Ok(None);
    }
    let node = link.space_jid.node().map(|node| node.to_string());
    if node.is_none() {
        warn!(
            room = %room_jid,
            channel_id,
            linked_space = %link.space_jid,
            "Refusing to repair managed MUC Space parent without a Space node"
        );
    }
    Ok(node)
}

/// A check on the channel of `room_jid`, answered by the store of the tenant
/// running the room's MUC service.
async fn check_channel_permission(
    state: &WebSocketState,
    room_jid: &BareJid,
    object: Object,
    subject: Subject,
    permission: Permission,
) -> Result<bool, ()> {
    let response = state
        .deps
        .app_state
        .room_permissions(room_jid)
        .map_err(|error| {
            warn!(error = ?error, "No authorization store for managed MUC join");
        })?
        .check(CheckPermission {
            subject,
            permission,
            object,
        })
        .await
        .map_err(|error| {
            warn!(error = ?error, "Permission actor failed during managed MUC join");
        })?;
    Ok(response.allowed)
}

/// A check on the deployment's server object, which no room's tenant owns.
async fn check_deployment_permission(
    state: &WebSocketState,
    object: Object,
    subject: Subject,
    permission: Permission,
) -> Result<bool, ()> {
    let response = state
        .deps
        .app_state
        .permission_actor
        .ask(CheckPermission {
            subject,
            permission,
            object,
        })
        .await
        .map_err(|error| {
            warn!(error = ?error, "Permission actor failed during managed MUC join");
        })?;
    Ok(response.allowed)
}

pub(super) async fn server_permission_allowed(
    state: &WebSocketState,
    principal: Option<ResolvedPrincipal<'_>>,
    permission: Permission,
) -> Result<bool, ()> {
    let Some(principal) = principal else {
        return Ok(false);
    };
    state
        .deps
        .app_state
        .permission_actor
        .ask(CheckPermission {
            subject: Subject::user(&principal.user_jid),
            permission,
            object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
        })
        .await
        .map(|response| response.allowed)
        .map_err(|error| {
            warn!(error = %error, "Failed to authorize MUC creation");
        })
}

/// Derive the single-space id and channel id from a room's bare JID node.
///
/// Convention: node is the channel id.
/// Falls back to ("default", "default") if the node can't be parsed.
pub fn parse_room_jid_context(room_jid: &jid::BareJid) -> (String, String) {
    if let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) {
        return ("space".to_string(), channel_id);
    }
    ("default".to_string(), "default".to_string())
}

pub async fn get_managed_channel_for_room(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<Option<XmppChannelRecord>, String> {
    let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room_jid) else {
        return Ok(None);
    };
    let Some(catalog) = state.deps.app_state.tenant_key_for_room(room_jid) else {
        return Ok(None);
    };
    let actor = crate::server::routes::websocket::handlers::tenant_stores::db(state, room_jid)
        .global_actor()
        .clone();
    get_xmpp_channel(actor, &catalog, &channel_id).await
}
