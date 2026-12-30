//! Browsing, following and syncing Spaces that live on another server.
//!
//! A user signed in on one server can look at another server (XEP-0030
//! service discovery on its domain), then add one room, one Space, or every
//! public Space of that server, and the rooms they added follow the Space as
//! its host adds, renames and removes them. This module is the behaviour the
//! web client has in `chat/src/lib/xmpp/remote-server.ts` and
//! `remote-space-sync.ts`, written once for the native clients (Android,
//! Apple, Linux) on top of the same typed stanzas.
//!
//! Only standard shapes are on the wire:
//!
//! - XEP-0030 `disco#items` and `disco#info` find a server's MUC and Spaces
//!   services and list public rooms;
//! - XEP-0503 Spaces are XEP-0060 nodes whose items are XEP-0402
//!   `<conference/>` bookmarks; following one is a XEP-0060 subscription;
//! - XEP-0045 join and leave presence, and the user's own XEP-0402 PEP
//!   bookmarks with `autojoin`, record the rooms the user took.
//!
//! A subscription is not a room grant (XEP-0503), so following a Space joins
//! no room: each room is joined explicitly, and the host of the room decides.
//! A room a Space lists on another server is that Space's claim, so it is
//! flagged and never joined in bulk.
//!
//! The persisted record of followed Spaces lives behind
//! [`FollowedSpaceStore`], which the platform implements (ADR-0019: durable
//! storage sits behind a foreign trait).

mod address;
mod bookmarks;
mod browse;
mod driver;
mod error;
mod space_read;
mod sync;
mod types;
mod verbs;

#[cfg(test)]
mod tests;

pub use address::{parse_server_domain, room_is_hosted_by, server_domain, SpaceAddress};
pub use browse::{browse_server, choose_services};
pub use driver::{FollowedSpaceStore, MemoryFollowedSpaceStore, RemoteSpaceDriver};
pub use error::RemoteSpaceError;
pub use sync::{diff_space_rooms, space_room_change, SpaceRoomChange, SpaceRoomDiff};
pub use types::{
    AddOutcome, FollowedRoom, FollowedSpace, Joined, RemoteRoom, RemoteSpace, RemoteSpaceEvent,
    RemovalOutcome, RoomHosting, ServerListing, ServerServices, SpaceJoin,
};
pub use verbs::RemoteSpaces;
