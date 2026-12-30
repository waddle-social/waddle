//! Values the remote-space verbs take and return.

use jid::{BareJid, DomainPart};

use super::address::SpaceAddress;

/// The two services of a server that matter here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerServices {
    /// The browsed server.
    pub domain: DomainPart,
    /// Its XEP-0045 MUC service, when it lists one.
    pub muc: Option<BareJid>,
    /// Its XEP-0503 Spaces service, when it lists one.
    pub spaces: Option<BareJid>,
}

/// Where a listed room lives relative to the server being browsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomHosting {
    /// On the browsed server itself: the user can join it from here.
    Hosted,
    /// A Space listed a room on another server. That is the Space
    /// publisher's claim, so the room is shown but never joined in bulk.
    OtherServer,
}

/// A room a server or Space lists. Listing a room admits nobody: the room's
/// host decides each join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRoom {
    /// The room's bare JID.
    pub jid: BareJid,
    /// The name the listing gives it.
    pub name: Option<String>,
    /// Where it is hosted.
    pub hosting: RoomHosting,
}

impl RemoteRoom {
    /// Whether adding the Space or server this room was listed under joins it.
    #[must_use]
    pub fn joinable(&self) -> bool {
        self.hosting == RoomHosting::Hosted
    }
}

/// A public Space of a server with the rooms it lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpace {
    /// Where the Space lives.
    pub address: SpaceAddress,
    /// Its title.
    pub title: Option<String>,
    /// Its description.
    pub description: Option<String>,
    /// Its rooms; `None` when they could not be read.
    pub rooms: Option<Vec<RemoteRoom>>,
}

/// Everything a user can add from a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerListing {
    /// The services the listing came from.
    pub services: ServerServices,
    /// Its public Spaces.
    pub spaces: Vec<RemoteSpace>,
    /// Public rooms of its MUC service that no listed Space holds.
    pub loose_rooms: Vec<RemoteRoom>,
}

/// A room as the last-applied listing of a followed Space had it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedRoom {
    /// The room's bare JID.
    pub jid: BareJid,
    /// The name the Space gave it.
    pub name: Option<String>,
}

/// A Space the user follows, as persisted per account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedSpace {
    /// Where the Space lives.
    pub address: SpaceAddress,
    /// Its title when it was last read.
    pub name: Option<String>,
    /// The host's id of the subscription, to end exactly that one.
    pub subscription_id: Option<String>,
    /// The rooms the Space listed when last applied. A later change to the
    /// Space, told by a notification or found when it is read again, is the
    /// difference between this and the listing.
    pub rooms: Vec<FollowedRoom>,
    /// Rooms the Space adds later are joined too.
    pub join_new: bool,
}

/// Whether following a Space also joins its rooms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceJoin {
    /// Join the rooms the Space's server hosts, and those it adds later.
    AllRooms,
    /// Only follow: record the rooms, join none.
    FollowOnly,
}

/// A change to the rooms of a followed Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSpaceEvent {
    /// The Space lists a room it did not.
    RoomAdded {
        /// The Space.
        space: SpaceAddress,
        /// The room.
        room: BareJid,
        /// Its name.
        name: Option<String>,
        /// This client joined it (it is hosted by the Space's server and the
        /// user chose to join new rooms).
        joined: bool,
    },
    /// The Space no longer lists a room; it was left and its bookmark deleted.
    RoomRemoved {
        /// The Space.
        space: SpaceAddress,
        /// The room.
        room: BareJid,
    },
    /// The Space gave a room another name.
    RoomRenamed {
        /// The Space.
        space: SpaceAddress,
        /// The room.
        room: BareJid,
        /// Its new name.
        name: Option<String>,
    },
}

/// What adding a channel, Space or whole server did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddOutcome {
    /// Spaces now followed.
    pub followed: Vec<SpaceAddress>,
    /// Rooms joined and bookmarked with autojoin.
    pub joined: Vec<BareJid>,
    /// Rooms joined but not bookmarked: the server does not honour
    /// publish-options for private data, or the write failed. Other
    /// devices will not list them.
    pub joined_unsaved: Vec<BareJid>,
    /// Rooms whose join could not be sent.
    pub failed: Vec<BareJid>,
    /// Rooms listed on another server, left alone.
    pub other_server: Vec<BareJid>,
}

/// Whether a joined room's bookmark was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joined {
    /// Joined and bookmarked with autojoin.
    Saved,
    /// Joined, but the bookmark was not saved.
    NotSaved,
}

/// What removing a channel, Space or whole server did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemovalOutcome {
    /// Spaces no longer followed.
    pub unfollowed: Vec<SpaceAddress>,
    /// Spaces whose host could not be told to end the subscription; they are
    /// no longer followed here regardless.
    pub unsubscribe_failed: Vec<SpaceAddress>,
    /// Rooms left, with their bookmarks deleted.
    pub removed: Vec<BareJid>,
    /// Rooms whose bookmark could not be deleted.
    pub failed: Vec<BareJid>,
}
