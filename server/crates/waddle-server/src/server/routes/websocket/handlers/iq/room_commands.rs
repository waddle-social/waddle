use std::time::Duration;

use jid::{BareJid, FullJid};
use tracing::warn;
use waddle_xmpp::admin::{
    CHANNEL_TYPE_GROUP_DM, NS_CALL_ADMIT, NS_CALL_DENY, NS_CALL_LOCK, NS_CALL_MUTE_ALL,
    NS_CALL_REMOVE, NS_CALL_UNLOCK, NS_CALL_WAITING_ROOM, NS_GROUP_DM_RENAME,
};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::{StanzaErrorCondition, StanzaErrorType, XmppError};
use waddle_xmpp_core::types::Affiliation;
use xmpp_parsers::stanza_error::StanzaError;

use super::extension_forms::CommandBoundary;
use super::{get_managed_channel_for_room, get_room_actor, WebSocketState};
use crate::admin::channels::has_durable_group_dm_membership;
use crate::call_binding::CallWaitingRoom;
use crate::permissions::{CheckPermission, Object, ObjectType, Permission, Subject};

use super::permissions::stanza_error_from_parts;
use super::room_call_mute_all::authorize;
use crate::permissions::host_grant::RoomGate;

pub(super) const ROOM_COMMAND_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoomCommandEligibility<T = ()> {
    Offered(T),
    Forbidden,
    Hidden,
    MissingRoom,
}

impl<T> RoomCommandEligibility<T> {
    fn erase_details(self) -> RoomCommandEligibility {
        match self {
            Self::Offered(_) => RoomCommandEligibility::Offered(()),
            Self::Forbidden => RoomCommandEligibility::Forbidden,
            Self::Hidden => RoomCommandEligibility::Hidden,
            Self::MissingRoom => RoomCommandEligibility::MissingRoom,
        }
    }

    pub(super) fn require_offered(self) -> Result<T, RoomCommandError> {
        match self {
            Self::Offered(value) => Ok(value),
            Self::Forbidden => Err(RoomCommandError::ModeratorRequired),
            Self::Hidden | Self::MissingRoom => Err(RoomCommandError::Hidden),
        }
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(super) enum RoomCommandError {
    #[error("command is unavailable to the requester")]
    Hidden,
    #[error("room does not exist")]
    MissingRoom,
    #[error("moderator role required")]
    ModeratorRequired,
    #[error("room lookup failed")]
    RoomLookup,
    #[error("room authority is unavailable")]
    AuthorityUnavailable,
    #[error("call binding lookup failed")]
    BindingLookup,
    #[error("room membership lookup failed")]
    MembershipLookup,
}

impl RoomCommandError {
    fn stanza_parts(self, hidden_text: &str) -> (StanzaErrorType, StanzaErrorCondition, String) {
        match self {
            Self::Hidden => (
                StanzaErrorType::Cancel,
                StanzaErrorCondition::ItemNotFound,
                hidden_text.to_owned(),
            ),
            Self::MissingRoom => (
                StanzaErrorType::Cancel,
                StanzaErrorCondition::ItemNotFound,
                "Requested room not found.".to_owned(),
            ),
            Self::ModeratorRequired => (
                StanzaErrorType::Auth,
                StanzaErrorCondition::Forbidden,
                "A live room moderator role is required.".to_owned(),
            ),
            Self::RoomLookup
            | Self::AuthorityUnavailable
            | Self::BindingLookup
            | Self::MembershipLookup => (
                StanzaErrorType::Wait,
                StanzaErrorCondition::InternalServerError,
                "Internal server error.".to_owned(),
            ),
        }
    }

    pub(super) fn stanza_error(self, hidden_text: &str) -> StanzaError {
        let (error_type, condition, text) = self.stanza_parts(hidden_text);
        stanza_error_from_parts(error_type, condition, Some(text), None)
    }

    pub(super) fn execute_error(self) -> XmppError {
        let (error_type, condition, text) =
            self.stanza_parts("Command node not found on this service");
        XmppError::Stanza {
            error_type,
            condition,
            text: Some(text),
        }
    }
}

pub(super) async fn check_room_command_gate(
    state: &WebSocketState,
    room: &BareJid,
) -> Result<(), RoomCommandError> {
    match state.deps.app_state.host_grants.room(room).await {
        RoomGate::Unmanaged => Ok(()),
        RoomGate::Unavailable => Err(RoomCommandError::AuthorityUnavailable),
    }
}

/// What a requester wants of a room command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoomCommandStep {
    /// To discover it or to start it.
    Offer,
    /// To submit or cancel the form it was given, in the session it opened.
    /// Another moderator may have raised the waiting room to its highest
    /// level in the meantime, so that command's own handler answers for the
    /// level.
    Continuation,
}

/// Evaluate both lock commands against one snapshot so a transition
/// cannot advertise lock and unlock in the same command list.
struct HostControls {
    eligibility: RoomCommandEligibility,
    locked: bool,
    /// Whether the call's waiting room is below its highest level.
    raisable: bool,
    has_waiters: bool,
}

impl HostControls {
    async fn load(
        state: &WebSocketState,
        room: &BareJid,
        requester: &FullJid,
        check_waiters: bool,
    ) -> Result<Self, RoomCommandError> {
        let eligibility = authorize(state, room, requester, None).await?;
        let (locked, raisable, has_waiters) =
            if let RoomCommandEligibility::Offered(host) = &eligibility {
                let manager = state
                    .deps
                    .app_state
                    .call_binding_manager()
                    .ok_or(RoomCommandError::BindingLookup)?;
                let locked = manager.call_locked(&host.binding).await.map_err(|error| {
                    warn!(%room, %error, "Could not read call lock");
                    RoomCommandError::BindingLookup
                })?;
                let waiting_room = manager.waiting_room(&host.binding).await.map_err(|error| {
                    warn!(%room, %error, "Could not read call waiting-room level");
                    RoomCommandError::BindingLookup
                })?;
                let raisable = matches!(
                    waiting_room,
                    CallWaitingRoom::Level(level) if level < WaitingRoomLevel::Everyone
                );
                let has_waiters =
                    if check_waiters && matches!(waiting_room, CallWaitingRoom::Level(_)) {
                        manager.has_waiters(&host.binding).await.map_err(|error| {
                            warn!(%room, %error, "Could not read call waiting list");
                            RoomCommandError::BindingLookup
                        })?
                    } else {
                        false
                    };
                (locked, raisable, has_waiters)
            } else {
                (false, false, false)
            };
        Ok(Self {
            eligibility: eligibility.erase_details(),
            locked,
            raisable,
            has_waiters,
        })
    }

    fn check(&self, node: &str, step: RoomCommandStep) -> RoomCommandEligibility {
        if self.eligibility != RoomCommandEligibility::Offered(()) {
            return if matches!(node, NS_CALL_ADMIT | NS_CALL_DENY)
                && self.eligibility == RoomCommandEligibility::Forbidden
            {
                RoomCommandEligibility::Hidden
            } else {
                self.eligibility
            };
        }
        match node {
            NS_CALL_LOCK if !self.locked => self.eligibility,
            NS_CALL_UNLOCK if self.locked => self.eligibility,
            NS_CALL_WAITING_ROOM if self.raisable || step == RoomCommandStep::Continuation => {
                self.eligibility
            }
            NS_CALL_ADMIT | NS_CALL_DENY
                if self.has_waiters || step == RoomCommandStep::Continuation =>
            {
                self.eligibility
            }
            NS_CALL_MUTE_ALL | NS_CALL_REMOVE => self.eligibility,
            _ => RoomCommandEligibility::Hidden,
        }
    }
}

pub(super) async fn room_command_eligibility(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
    node: &str,
    step: RoomCommandStep,
) -> Result<RoomCommandEligibility, RoomCommandError> {
    let Some(requester) = requester.filter(|_| room.node().is_some()) else {
        return Ok(RoomCommandEligibility::Hidden);
    };
    match node {
        NS_GROUP_DM_RENAME => rename_eligibility(state, room, &requester.to_bare()).await,
        NS_CALL_MUTE_ALL | NS_CALL_REMOVE | NS_CALL_LOCK | NS_CALL_UNLOCK
        | NS_CALL_WAITING_ROOM | NS_CALL_ADMIT | NS_CALL_DENY => Ok(HostControls::load(
            state,
            room,
            requester,
            matches!(node, NS_CALL_ADMIT | NS_CALL_DENY) && step == RoomCommandStep::Offer,
        )
        .await?
        .check(node, step)),
        _ => Ok(RoomCommandEligibility::Hidden),
    }
}

pub(super) async fn offered_room_commands(
    state: &WebSocketState,
    room: &BareJid,
    requester: Option<&FullJid>,
) -> Result<Vec<(String, String)>, RoomCommandError> {
    let Some(requester) = requester.filter(|_| room.node().is_some()) else {
        return Ok(Vec::new());
    };
    let registry = &state.deps.protocol.command_registry;
    let mut offered = Vec::new();
    let controls = HostControls::load(state, room, requester, true).await?;
    for (node, name) in registry.list_commands().await {
        if CommandBoundary::classify(&node) == CommandBoundary::MucRoom {
            let eligibility = match node.as_str() {
                NS_GROUP_DM_RENAME => rename_eligibility(state, room, &requester.to_bare()).await?,
                _ => controls.check(&node, RoomCommandStep::Offer),
            };
            match eligibility {
                RoomCommandEligibility::Offered(()) => offered.push((node, name)),
                RoomCommandEligibility::MissingRoom => return Err(RoomCommandError::MissingRoom),
                RoomCommandEligibility::Hidden | RoomCommandEligibility::Forbidden => {}
            }
        }
    }
    Ok(offered)
}

async fn rename_eligibility(
    state: &WebSocketState,
    room: &BareJid,
    requester: &BareJid,
) -> Result<RoomCommandEligibility, RoomCommandError> {
    check_room_command_gate(state, room).await?;
    if let Some(actor) = get_room_actor(state, room).await {
        let snapshot = actor
            .ask(GetSnapshot)
            .reply_timeout(ROOM_COMMAND_LOOKUP_TIMEOUT)
            .await
            .map_err(|error| {
                warn!(%room, ?error, "Could not load room snapshot for group DM rename");
                RoomCommandError::RoomLookup
            })?;
        if !snapshot.room.config.group_dm {
            return Ok(RoomCommandEligibility::Hidden);
        }
        let member = snapshot.room.affiliation(requester) >= Affiliation::Member
            || has_durable_group_dm_membership(&state.deps.app_state, room, requester).await;
        return Ok(rename_offer(member));
    }

    let Some(channel) = get_managed_channel_for_room(state, room)
        .await
        .map_err(|error| {
            warn!(%room, %error, "Could not load persisted room for group DM rename");
            RoomCommandError::RoomLookup
        })?
    else {
        return Ok(RoomCommandEligibility::MissingRoom);
    };
    if channel.channel_type != CHANNEL_TYPE_GROUP_DM {
        return Ok(RoomCommandEligibility::Hidden);
    }
    let Some(channel_id) = waddle_xmpp::parse_managed_room_jid(room) else {
        return Ok(RoomCommandEligibility::MissingRoom);
    };
    if has_durable_group_dm_membership(&state.deps.app_state, room, requester).await {
        return Ok(RoomCommandEligibility::Offered(()));
    }
    let permissions = state
        .deps
        .app_state
        .room_permissions(room)
        .map_err(|error| {
            warn!(%room, ?error, "Could not resolve group DM permissions");
            RoomCommandError::MembershipLookup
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
            RoomCommandError::MembershipLookup
        })
}

fn rename_offer(member: bool) -> RoomCommandEligibility {
    if member {
        RoomCommandEligibility::Offered(())
    } else {
        RoomCommandEligibility::Hidden
    }
}
