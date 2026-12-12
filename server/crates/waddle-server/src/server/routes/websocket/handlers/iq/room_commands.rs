use std::time::Duration;

use jid::{BareJid, FullJid};
use tracing::warn;
use waddle_xmpp::admin::{CHANNEL_TYPE_GROUP_DM, NS_GROUP_DM_RENAME};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp_core::types::Affiliation;

use super::extension_forms::CommandBoundary;
use super::{get_managed_channel_for_room, get_room_actor, WebSocketState};
use crate::admin::channels::has_durable_group_dm_membership;
use crate::permissions::{CheckPermission, Object, ObjectType, Permission, Subject};

use super::room_call_mute_all::{authorize, NODE_CALL_MUTE_ALL};

pub(super) const ROOM_COMMAND_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoomCommandEligibility<T = ()> {
    Offered(T),
    Forbidden,
    Hidden,
}

impl<T> RoomCommandEligibility<T> {
    fn without_context(self) -> RoomCommandEligibility {
        match self {
            Self::Offered(_) => RoomCommandEligibility::Offered(()),
            Self::Forbidden => RoomCommandEligibility::Forbidden,
            Self::Hidden => RoomCommandEligibility::Hidden,
        }
    }
}

pub(super) async fn room_command_eligibility(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
    node: &str,
) -> Result<RoomCommandEligibility, ()> {
    let Some(requester) = requester.filter(|_| room.node().is_some()) else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    match node {
        NS_GROUP_DM_RENAME => rename_eligibility(state, room, &requester.to_bare()).await,
        NODE_CALL_MUTE_ALL => authorize(state, room, requester)
            .await
            .map(RoomCommandEligibility::without_context),
        _ => Ok(RoomCommandEligibility::Hidden),
    }
}

pub(super) async fn offered_room_commands(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
) -> Result<Vec<(String, String)>, ()> {
    let registry = &state.deps.protocol.command_registry;
    let mut offered = Vec::new();
    for (node, name) in registry.list_commands().await {
        if CommandBoundary::classify(&node) == CommandBoundary::MucRoom
            && room_command_eligibility(state, room, requester, &node).await?
                == RoomCommandEligibility::Offered(())
        {
            offered.push((node, name));
        }
    }
    Ok(offered)
}

async fn rename_eligibility(
    state: &WebSocketState,
    room: &BareJid,
    requester: &BareJid,
) -> Result<RoomCommandEligibility, ()> {
    if let Some(actor) = get_room_actor(state, room).await {
        let snapshot = actor
            .ask(GetSnapshot)
            .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
            .await
            .map_err(|error| {
                warn!(%room, ?error, "Could not load room snapshot for group DM rename");
            })?;
        if !snapshot.room.config.group_dm {
            return Ok(RoomCommandEligibility::Hidden);
        }
        let member = snapshot.room.affiliation(requester) >= Affiliation::Member
            || has_durable_group_dm_membership(&state.deps.app_state, room, requester).await;
        return Ok(rename_offer(member));
    }

    let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room) else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    let channel = get_managed_channel_for_room(state, room)
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not load persisted room for group DM rename");
        })?;
    if !channel.is_some_and(|channel| channel.channel_type == CHANNEL_TYPE_GROUP_DM) {
        return Ok(RoomCommandEligibility::Hidden);
    }
    if has_durable_group_dm_membership(&state.deps.app_state, room, requester).await {
        return Ok(RoomCommandEligibility::Offered(()));
    }
    let permissions = state
        .deps
        .app_state
        .room_permissions(room)
        .map_err(|error| {
            warn!(%room, ?error, "Could not resolve group DM permissions");
        })?;
    permissions
        .check(CheckPermission {
            subject: Subject::user(requester.to_string()),
            permission: Permission::Member,
            object: Object::new(ObjectType::Channel, channel_id),
        })
        .await
        .map(|reply| rename_offer(reply.allowed))
        .map_err(|error| {
            warn!(%room, ?error, "Could not check group DM membership");
        })
}

fn rename_offer(member: bool) -> RoomCommandEligibility {
    if member {
        RoomCommandEligibility::Offered(())
    } else {
        RoomCommandEligibility::Hidden
    }
}
