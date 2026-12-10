use crate::permissions::Permission;
use crate::server::declared_rooms::DeclaredRooms;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManagedChannelServerPolicy {
    ChannelOnly,
    DeploymentOwnerOnly,
    DeploymentMembership,
}

/// The deployment-wide policy of `channel_id` for `permission`, from the
/// room its tenant declares: every member of the tenant views and reads a
/// declared room, and posts in it unless only owners post there. A room the
/// tenant does not declare (one administrators created) has no
/// deployment-wide policy: its own grants decide.
pub(crate) fn server_policy_for_managed_channel(
    rooms: &DeclaredRooms,
    channel_id: &str,
    permission: &Permission,
) -> ManagedChannelServerPolicy {
    let Some(room) = rooms.get(channel_id) else {
        return ManagedChannelServerPolicy::ChannelOnly;
    };
    match permission {
        Permission::SendMessage if room.owners_post() => {
            ManagedChannelServerPolicy::DeploymentOwnerOnly
        }
        Permission::View | Permission::Read | Permission::SendMessage => {
            ManagedChannelServerPolicy::DeploymentMembership
        }
        _ => ManagedChannelServerPolicy::ChannelOnly,
    }
}

pub(crate) const DEPLOYMENT_MEMBERSHIP_PERMISSIONS: [Permission; 3] =
    [Permission::Owner, Permission::Admin, Permission::Member];
