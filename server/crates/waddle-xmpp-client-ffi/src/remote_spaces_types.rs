//! UniFFI records, enums and callback interfaces for browsing, following
//! and syncing Spaces on other servers.
//!
//! Core values (`waddle_xmpp_client::remote_spaces`) convert to and from
//! these by exhaustive field copies; nothing here carries protocol XML.

use jid::BareJid;
use waddle_xmpp_client::discovery::SpaceNode;
use waddle_xmpp_client::remote_spaces::{
    AddOutcome, FollowedRoom, FollowedSpace, RemoteRoom, RemoteSpace, RemoteSpaceEvent,
    RemovalOutcome, ServerListing, SpaceAddress,
};

use crate::WaddleError;

/// A Space on a Spaces service (XEP-0503): the PubSub node holding its rooms.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleSpaceAddress {
    /// The Spaces service, a domain-only bare JID such as `spaces.example.org`.
    pub service: BareJid,
    /// The Space's PubSub node.
    pub node: String,
}

/// A room a server or Space lists. Listing a room admits nobody: the room's
/// host decides each join.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleRemoteRoom {
    pub jid: BareJid,
    pub name: Option<String>,
    /// `true` when the browsed server itself hosts the room, so adding the
    /// Space or server joins it. `false` for a room a Space lists on
    /// another server: show it, never join it in bulk.
    pub joinable: bool,
}

/// A public Space of a server with the rooms it lists.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleRemoteSpace {
    pub address: WaddleSpaceAddress,
    pub title: Option<String>,
    pub description: Option<String>,
    /// The Space's rooms; `None` when they could not be read.
    pub rooms: Option<Vec<WaddleRemoteRoom>>,
}

/// Everything a user can add from a server.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleServerListing {
    /// The browsed server's canonical domain.
    pub domain: String,
    /// Its XEP-0045 MUC service, when it lists one.
    pub muc_service: Option<BareJid>,
    /// Its XEP-0503 Spaces service, when it lists one.
    pub spaces_service: Option<BareJid>,
    pub spaces: Vec<WaddleRemoteSpace>,
    /// Public rooms of its MUC service that no listed Space holds.
    pub loose_rooms: Vec<WaddleRemoteRoom>,
}

/// A room as the last-applied listing of a followed Space had it.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleFollowedRoom {
    pub jid: BareJid,
    pub name: Option<String>,
}

/// A Space the account follows. This is what a [`WaddleFollowedSpaceStore`]
/// persists, and what a sidebar groups rooms under.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct WaddleFollowedSpace {
    pub address: WaddleSpaceAddress,
    pub name: Option<String>,
    /// The host's id of the subscription.
    pub subscription_id: Option<String>,
    /// The rooms the Space listed when last applied.
    pub rooms: Vec<WaddleFollowedRoom>,
    /// Rooms the Space adds later are joined too.
    pub join_new: bool,
}

/// A change to the rooms of a followed Space.
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum WaddleRemoteSpaceEvent {
    /// The Space lists a room it did not. `joined` is `true` when this
    /// client joined it (hosted by the Space's server, and the user chose
    /// to join new rooms).
    RoomAdded {
        space: WaddleSpaceAddress,
        room: BareJid,
        name: Option<String>,
        joined: bool,
    },
    /// The Space no longer lists a room; it was left and its bookmark deleted.
    RoomRemoved {
        space: WaddleSpaceAddress,
        room: BareJid,
    },
    /// The Space gave a room another name.
    RoomRenamed {
        space: WaddleSpaceAddress,
        room: BareJid,
        name: Option<String>,
    },
}

/// What adding a channel, Space or whole server did.
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq, Eq)]
pub struct WaddleAddOutcome {
    /// Spaces now followed.
    pub followed: Vec<WaddleSpaceAddress>,
    /// Rooms joined and bookmarked with autojoin.
    pub joined: Vec<BareJid>,
    /// Rooms joined but not bookmarked: other devices will not list them.
    pub joined_unsaved: Vec<BareJid>,
    /// Rooms whose join could not be sent.
    pub failed: Vec<BareJid>,
    /// Rooms listed on another server, left alone.
    pub other_server: Vec<BareJid>,
}

/// What removing a Space or whole server did.
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq, Eq)]
pub struct WaddleRemovalOutcome {
    /// Spaces no longer followed.
    pub unfollowed: Vec<WaddleSpaceAddress>,
    /// Spaces whose host could not be told to end the subscription; they
    /// are no longer followed here regardless.
    pub unsubscribe_failed: Vec<WaddleSpaceAddress>,
    /// Rooms left, with their bookmarks deleted.
    pub removed: Vec<BareJid>,
    /// Rooms whose bookmark could not be deleted.
    pub failed: Vec<BareJid>,
}

/// Durable storage of the Spaces an account follows, implemented by the
/// platform (a file, a database). The core calls `load` once when the
/// account first uses remote Spaces and `save` after every change. Losing
/// the record only stops automatic changes: joins and bookmarks are the
/// user's own and live on the server.
#[uniffi::export(callback_interface)]
pub trait WaddleFollowedSpaceStore: Send + Sync {
    fn load(&self, account: BareJid) -> Vec<WaddleFollowedSpace>;
    fn save(&self, account: BareJid, spaces: Vec<WaddleFollowedSpace>);
}

/// Receives room changes of followed Spaces that arrive while connected
/// (PubSub notifications, and the re-read of every followed Space when a
/// session becomes ready).
#[uniffi::export(callback_interface)]
pub trait WaddleRemoteSpaceListener: Send + Sync {
    fn on_remote_space_event(&self, event: WaddleRemoteSpaceEvent);
}

// ── Core → FFI ───────────────────────────────────────────────────────────────

impl From<SpaceAddress> for WaddleSpaceAddress {
    fn from(address: SpaceAddress) -> Self {
        Self {
            service: address.service,
            node: address.node.as_str().to_owned(),
        }
    }
}

impl From<RemoteRoom> for WaddleRemoteRoom {
    fn from(room: RemoteRoom) -> Self {
        let joinable = room.joinable();
        Self {
            jid: room.jid,
            name: room.name,
            joinable,
        }
    }
}

impl From<RemoteSpace> for WaddleRemoteSpace {
    fn from(space: RemoteSpace) -> Self {
        Self {
            address: space.address.into(),
            title: space.title,
            description: space.description,
            rooms: space
                .rooms
                .map(|rooms| rooms.into_iter().map(Into::into).collect()),
        }
    }
}

impl From<ServerListing> for WaddleServerListing {
    fn from(listing: ServerListing) -> Self {
        Self {
            domain: listing.services.domain.as_str().to_owned(),
            muc_service: listing.services.muc,
            spaces_service: listing.services.spaces,
            spaces: listing.spaces.into_iter().map(Into::into).collect(),
            loose_rooms: listing.loose_rooms.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<FollowedRoom> for WaddleFollowedRoom {
    fn from(room: FollowedRoom) -> Self {
        Self {
            jid: room.jid,
            name: room.name,
        }
    }
}

impl From<FollowedSpace> for WaddleFollowedSpace {
    fn from(space: FollowedSpace) -> Self {
        Self {
            address: space.address.into(),
            name: space.name,
            subscription_id: space.subscription_id,
            rooms: space.rooms.into_iter().map(Into::into).collect(),
            join_new: space.join_new,
        }
    }
}

impl From<RemoteSpaceEvent> for WaddleRemoteSpaceEvent {
    fn from(event: RemoteSpaceEvent) -> Self {
        match event {
            RemoteSpaceEvent::RoomAdded {
                space,
                room,
                name,
                joined,
            } => Self::RoomAdded {
                space: space.into(),
                room,
                name,
                joined,
            },
            RemoteSpaceEvent::RoomRemoved { space, room } => Self::RoomRemoved {
                space: space.into(),
                room,
            },
            RemoteSpaceEvent::RoomRenamed { space, room, name } => Self::RoomRenamed {
                space: space.into(),
                room,
                name,
            },
        }
    }
}

impl From<AddOutcome> for WaddleAddOutcome {
    fn from(outcome: AddOutcome) -> Self {
        Self {
            followed: outcome.followed.into_iter().map(Into::into).collect(),
            joined: outcome.joined,
            joined_unsaved: outcome.joined_unsaved,
            failed: outcome.failed,
            other_server: outcome.other_server,
        }
    }
}

impl From<RemovalOutcome> for WaddleRemovalOutcome {
    fn from(outcome: RemovalOutcome) -> Self {
        Self {
            unfollowed: outcome.unfollowed.into_iter().map(Into::into).collect(),
            unsubscribe_failed: outcome
                .unsubscribe_failed
                .into_iter()
                .map(Into::into)
                .collect(),
            removed: outcome.removed,
            failed: outcome.failed,
        }
    }
}

// ── FFI → core ───────────────────────────────────────────────────────────────

impl WaddleSpaceAddress {
    /// The core address, refusing a blank node.
    pub(crate) fn to_core(&self) -> Result<SpaceAddress, WaddleError> {
        Ok(SpaceAddress {
            service: self.service.clone(),
            node: SpaceNode::try_new(self.node.clone()).ok_or(WaddleError::InvalidArgument)?,
        })
    }
}

impl From<WaddleFollowedRoom> for FollowedRoom {
    fn from(room: WaddleFollowedRoom) -> Self {
        Self {
            jid: room.jid,
            name: room.name,
        }
    }
}

impl WaddleFollowedSpace {
    /// The core record; `None` for a stored entry with a blank node, which
    /// names no Space.
    pub(crate) fn into_core(self) -> Option<FollowedSpace> {
        Some(FollowedSpace {
            address: self.address.to_core().ok()?,
            name: self.name,
            subscription_id: self.subscription_id,
            rooms: self.rooms.into_iter().map(Into::into).collect(),
            join_new: self.join_new,
        })
    }
}
