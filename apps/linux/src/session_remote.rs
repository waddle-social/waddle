//! Other servers' channels and Spaces over the session's `WaddleClient`.
//!
//! Like `session_rooms.rs` this only adapts: the FFI records become the
//! plain types `remote_servers.rs` works with. It also holds what the core
//! asks the platform for: the file that keeps the followed Spaces
//! ([`FileStore`]) and the listener that carries a Space's room changes to
//! the window ([`Listener`]).

use std::path::PathBuf;
use std::sync::Arc;

use jid::BareJid;
use serde::{Deserialize, Serialize};
use waddle_xmpp_client_ffi::{
    WaddleAddOutcome, WaddleError, WaddleFollowedRoom, WaddleFollowedSpace,
    WaddleFollowedSpaceStore, WaddleRemoteRoom, WaddleRemoteSpaceEvent, WaddleRemoteSpaceListener,
    WaddleRemovalOutcome, WaddleServerListing, WaddleSpaceAddress,
};

use crate::account_files;
use crate::remote_servers::{
    AddReport, Failure, Followed, ListedRoom, ListedSpace, Listing, RemoveReport, SpaceEvent,
    SpaceKey,
};
use crate::runtime;
use crate::session::{Session, SessionEvent};

// ── FFI records → plain values ──────────────────────────────────────────

fn key_from(address: &WaddleSpaceAddress) -> SpaceKey {
    SpaceKey {
        service: address.service.to_string(),
        node: address.node.clone(),
    }
}

fn address_of(key: &SpaceKey) -> Option<WaddleSpaceAddress> {
    Some(WaddleSpaceAddress {
        service: key.service.parse::<BareJid>().ok()?,
        node: key.node.clone(),
    })
}

fn failure_from(error: &WaddleError) -> Failure {
    match error {
        WaddleError::NotConnected => Failure::NotConnected,
        WaddleError::InvalidArgument | WaddleError::InvalidJid => Failure::BadAddress,
        WaddleError::Timeout | WaddleError::Transport => Failure::Unreachable,
        WaddleError::Stanza { condition, .. } => Failure::Refused(condition.clone()),
        _ => Failure::Other,
    }
}

fn listed_room(room: WaddleRemoteRoom) -> ListedRoom {
    ListedRoom {
        jid: room.jid.to_string(),
        name: room.name,
        joinable: room.joinable,
    }
}

fn listing_from(listing: WaddleServerListing) -> Listing {
    Listing {
        domain: listing.domain,
        spaces: listing
            .spaces
            .into_iter()
            .map(|space| ListedSpace {
                key: key_from(&space.address),
                title: space.title,
                description: space.description,
                rooms: space
                    .rooms
                    .map(|rooms| rooms.into_iter().map(listed_room).collect()),
            })
            .collect(),
        loose_rooms: listing.loose_rooms.into_iter().map(listed_room).collect(),
    }
}

fn followed_from(space: WaddleFollowedSpace) -> Followed {
    Followed {
        key: key_from(&space.address),
        name: space.name,
        rooms: space.rooms.into_iter().map(|r| r.jid.to_string()).collect(),
    }
}

fn add_report(outcome: &WaddleAddOutcome) -> AddReport {
    AddReport {
        followed: outcome.followed.len(),
        joined: outcome
            .joined
            .iter()
            .chain(&outcome.joined_unsaved)
            .map(ToString::to_string)
            .collect(),
        not_saved: outcome.joined_unsaved.len(),
        failed: outcome.failed.len(),
        other_server: outcome.other_server.len(),
    }
}

fn remove_report(outcome: &WaddleRemovalOutcome) -> RemoveReport {
    RemoveReport {
        unfollowed: outcome.unfollowed.len(),
        unsubscribe_failed: outcome.unsubscribe_failed.len(),
        removed: outcome.removed.len(),
        failed: outcome.failed.len(),
    }
}

/// The Space and change a core event reports.
pub fn space_event_from(event: &WaddleRemoteSpaceEvent) -> (SpaceKey, SpaceEvent) {
    match event {
        WaddleRemoteSpaceEvent::RoomAdded {
            space,
            room,
            name,
            joined,
        } => (
            key_from(space),
            SpaceEvent::Added {
                room: room.to_string(),
                name: name.clone(),
                joined: *joined,
            },
        ),
        WaddleRemoteSpaceEvent::RoomRemoved { space, room } => (
            key_from(space),
            SpaceEvent::Removed {
                room: room.to_string(),
            },
        ),
        WaddleRemoteSpaceEvent::RoomRenamed { space, room, name } => (
            key_from(space),
            SpaceEvent::Renamed {
                room: room.to_string(),
                name: name.clone(),
            },
        ),
    }
}

// ── What the core asks of the platform ──────────────────────────────────

/// Carries a followed Space's room changes to the window.
pub struct Listener(pub async_channel::Sender<SessionEvent>);

impl WaddleRemoteSpaceListener for Listener {
    fn on_remote_space_event(&self, event: WaddleRemoteSpaceEvent) {
        let (space, event) = space_event_from(&event);
        let _ = self
            .0
            .send_blocking(SessionEvent::RemoteSpace { space, event });
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredFile {
    spaces: Vec<StoredSpace>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredSpace {
    service: String,
    node: String,
    name: Option<String>,
    subscription_id: Option<String>,
    rooms: Vec<StoredRoom>,
    join_new: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredRoom {
    jid: String,
    name: Option<String>,
}

impl StoredSpace {
    fn from_ffi(space: &WaddleFollowedSpace) -> Self {
        Self {
            service: space.address.service.to_string(),
            node: space.address.node.clone(),
            name: space.name.clone(),
            subscription_id: space.subscription_id.clone(),
            rooms: space
                .rooms
                .iter()
                .map(|room| StoredRoom {
                    jid: room.jid.to_string(),
                    name: room.name.clone(),
                })
                .collect(),
            join_new: space.join_new,
        }
    }

    /// `None` for an entry that names no Space (a damaged file).
    fn into_ffi(self) -> Option<WaddleFollowedSpace> {
        if self.node.trim().is_empty() {
            return None;
        }
        Some(WaddleFollowedSpace {
            address: WaddleSpaceAddress {
                service: self.service.parse().ok()?,
                node: self.node,
            },
            name: self.name,
            subscription_id: self.subscription_id,
            rooms: self
                .rooms
                .into_iter()
                .filter_map(|room| {
                    Some(WaddleFollowedRoom {
                        jid: room.jid.parse().ok()?,
                        name: room.name,
                    })
                })
                .collect(),
            join_new: self.join_new,
        })
    }
}

/// The Spaces an account follows, in `$XDG_STATE_HOME/waddle/`
/// (`Paths::followed_spaces`): one file for the account, written through a
/// temporary file and a rename. Without a state directory the core keeps
/// them in memory for the run. A missing or damaged file is no followed
/// Spaces; joins and bookmarks live on the server, so nothing else is lost.
pub struct FileStore {
    path: Option<PathBuf>,
}

impl FileStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }
}

impl WaddleFollowedSpaceStore for FileStore {
    fn load(&self, _account: BareJid) -> Vec<WaddleFollowedSpace> {
        let Some(path) = &self.path else {
            return Vec::new();
        };
        let file: StoredFile = account_files::read_json(path);
        file.spaces
            .into_iter()
            .filter_map(StoredSpace::into_ffi)
            .collect()
    }

    fn save(&self, _account: BareJid, spaces: Vec<WaddleFollowedSpace>) {
        let Some(path) = &self.path else {
            return;
        };
        let file = StoredFile {
            spaces: spaces.iter().map(StoredSpace::from_ffi).collect(),
        };
        if let Err(error) = account_files::write_json(path, &file) {
            tracing::warn!(%error, path = %path.display(), "could not save the followed Spaces");
        }
    }
}

// ── Verbs ───────────────────────────────────────────────────────────────

type Outcome<T> = Result<T, Failure>;

async fn run<T, F>(future: F) -> Outcome<T>
where
    F: std::future::Future<Output = Result<T, WaddleError>> + Send + 'static,
    T: Send + 'static,
{
    match runtime::spawn(future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            tracing::debug!(?error, "remote server request failed");
            Err(failure_from(&error))
        }
        Err(_) => Err(Failure::Other),
    }
}

impl Session {
    /// Where the core keeps and hears about followed Spaces. Called once,
    /// before the first connection, so no verb sees the in-memory default.
    pub(crate) fn remote_hooks(
        client: &Arc<waddle_xmpp_client_ffi::WaddleClient>,
        events: async_channel::Sender<SessionEvent>,
        store: Option<PathBuf>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        client.set_remote_space_listener(Box::new(Listener(events)));
        let client = Arc::clone(client);
        async move {
            client
                .set_followed_space_store(Box::new(FileStore::new(store)))
                .await;
        }
    }

    /// The Spaces this account follows, as persisted.
    pub async fn followed_spaces(&self) -> Outcome<Vec<Followed>> {
        let client = Arc::clone(&self.client);
        run(async move { client.followed_spaces().await })
            .await
            .map(|spaces| spaces.into_iter().map(followed_from).collect())
    }

    /// The avatar and banner the Space `space` publishes on its own server
    /// (https URLs only; the core drops the rest). `None` when it cannot be
    /// asked.
    pub async fn space_images(&self, space: &SpaceKey) -> Option<(Option<String>, Option<String>)> {
        let client = Arc::clone(&self.client);
        let (service, node) = (space.service.clone(), space.node.clone());
        let images = run(async move { client.space_images(service, node).await })
            .await
            .ok()?;
        Some((images.avatar_url, images.banner_url))
    }

    /// The name `domain` gives itself (its `server/im` disco#info identity),
    /// if it names one.
    pub async fn server_name(&self, domain: &str) -> Option<String> {
        let client = Arc::clone(&self.client);
        let domain = domain.to_string();
        runtime::spawn(async move { client.server_display_name(domain).await })
            .await
            .ok()
            .flatten()
    }

    /// The domain's Spaces, their rooms, and its public rooms outside any
    /// Space.
    pub async fn browse_server(&self, domain: &str) -> Outcome<Listing> {
        let client = Arc::clone(&self.client);
        let domain = domain.to_string();
        run(async move { client.browse_server(domain).await })
            .await
            .map(listing_from)
    }

    /// Add one channel: join it and bookmark it with autojoin.
    pub async fn add_channel(&self, room: &str, name: Option<String>) -> Outcome<AddReport> {
        let client = Arc::clone(&self.client);
        let room = room.to_string();
        run(async move { client.add_channel(room, name).await })
            .await
            .map(|outcome| add_report(&outcome))
    }

    /// Follow a Space and join the rooms its server hosts.
    pub async fn add_space(&self, space: &SpaceKey, name: Option<String>) -> Outcome<AddReport> {
        let address = address_of(space).ok_or(Failure::BadAddress)?;
        let client = Arc::clone(&self.client);
        run(async move { client.add_space(address, name).await })
            .await
            .map(|outcome| add_report(&outcome))
    }

    /// Follow every public Space of the server and join its rooms.
    pub async fn add_everything(&self, domain: &str) -> Outcome<AddReport> {
        let client = Arc::clone(&self.client);
        let domain = domain.to_string();
        run(async move { client.add_everything(domain).await })
            .await
            .map(|outcome| add_report(&outcome))
    }

    /// Leave one channel and delete its bookmark.
    pub async fn remove_channel(&self, room: &str) -> Outcome<()> {
        let client = Arc::clone(&self.client);
        let room = room.to_string();
        run(async move { client.remove_channel(room).await }).await
    }

    /// Unfollow a Space, leave its rooms and delete their bookmarks.
    /// Returns what was left, so the sidebar can drop those rooms.
    pub async fn remove_space(&self, space: &SpaceKey) -> Outcome<(RemoveReport, Vec<String>)> {
        let address = address_of(space).ok_or(Failure::BadAddress)?;
        let client = Arc::clone(&self.client);
        run(async move { client.remove_space(address).await })
            .await
            .map(|outcome| (remove_report(&outcome), removed_rooms(&outcome)))
    }

    /// Remove a whole server: its Spaces and every room on it.
    pub async fn remove_server(&self, domain: &str) -> Outcome<(RemoveReport, Vec<String>)> {
        let client = Arc::clone(&self.client);
        let domain = domain.to_string();
        run(async move { client.remove_server(domain).await })
            .await
            .map(|outcome| (remove_report(&outcome), removed_rooms(&outcome)))
    }
}

fn removed_rooms(outcome: &WaddleRemovalOutcome) -> Vec<String> {
    outcome.removed.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(node: &str) -> WaddleSpaceAddress {
        WaddleSpaceAddress {
            service: "spaces.waddle.social".parse().expect("jid"),
            node: node.to_string(),
        }
    }

    fn followed(node: &str) -> WaddleFollowedSpace {
        WaddleFollowedSpace {
            address: address(node),
            name: Some("General".into()),
            subscription_id: Some("sub-1".into()),
            rooms: vec![WaddleFollowedRoom {
                jid: "chat@muc.waddle.social".parse().expect("jid"),
                name: Some("chat".into()),
            }],
            join_new: true,
        }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("waddle-followed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    fn me() -> BareJid {
        "me@rawkode.chat".parse().expect("jid")
    }

    #[test]
    fn followed_spaces_survive_a_restart() {
        let dir = scratch();
        let path = dir.join("state").join("followed.json");
        let store = FileStore::new(Some(path.clone()));
        assert!(store.load(me()).is_empty(), "no file is no Spaces");
        store.save(me(), vec![followed("general"), followed("random")]);
        // A new store (a new run) reads the same Spaces back.
        let loaded = FileStore::new(Some(path.clone())).load(me());
        assert_eq!(loaded, vec![followed("general"), followed("random")]);
        store.save(me(), vec![]);
        assert!(FileStore::new(Some(path)).load(me()).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_damaged_or_partly_damaged_file_loses_only_what_it_cannot_name() {
        let dir = scratch();
        let path = dir.join("followed.json");
        let store = FileStore::new(Some(path.clone()));
        for contents in ["", "not json", "[1]", r#"{"spaces":"x"}"#] {
            std::fs::write(&path, contents).expect("write");
            assert!(store.load(me()).is_empty(), "{contents}");
        }
        std::fs::write(
            &path,
            r#"{"spaces":[
                {"service":"spaces.waddle.social","node":"general","join_new":true,
                 "rooms":[{"jid":"chat@muc.waddle.social"},{"jid":"not a jid"}]},
                {"service":"spaces.waddle.social","node":"  "},
                {"service":"","node":"nowhere"}
            ]}"#,
        )
        .expect("write");
        let loaded = store.load(me());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].address.node, "general");
        assert_eq!(loaded[0].rooms.len(), 1);
        assert!(loaded[0].join_new);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn without_a_state_directory_nothing_is_kept_and_nothing_fails() {
        let store = FileStore::new(None);
        store.save(me(), vec![followed("general")]);
        assert!(store.load(me()).is_empty());
    }

    #[test]
    fn saving_leaves_no_temporary_file() {
        let dir = scratch();
        let store = FileStore::new(Some(dir.join("followed.json")));
        store.save(me(), vec![followed("general")]);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .expect("lists")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["followed.json"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn core_events_become_space_events() {
        let room: BareJid = "chat@muc.waddle.social".parse().expect("jid");
        let (space, event) = space_event_from(&WaddleRemoteSpaceEvent::RoomAdded {
            space: address("general"),
            room: room.clone(),
            name: Some("chat".into()),
            joined: true,
        });
        assert_eq!(
            space,
            SpaceKey {
                service: "spaces.waddle.social".into(),
                node: "general".into()
            }
        );
        assert_eq!(
            event,
            SpaceEvent::Added {
                room: "chat@muc.waddle.social".into(),
                name: Some("chat".into()),
                joined: true
            }
        );
        let (_, event) = space_event_from(&WaddleRemoteSpaceEvent::RoomRemoved {
            space: address("general"),
            room: room.clone(),
        });
        assert_eq!(
            event,
            SpaceEvent::Removed {
                room: "chat@muc.waddle.social".into()
            }
        );
        let (_, event) = space_event_from(&WaddleRemoteSpaceEvent::RoomRenamed {
            space: address("general"),
            room,
            name: None,
        });
        assert_eq!(
            event,
            SpaceEvent::Renamed {
                room: "chat@muc.waddle.social".into(),
                name: None
            }
        );
    }

    #[test]
    fn errors_map_to_failures() {
        assert_eq!(
            failure_from(&WaddleError::NotConnected),
            Failure::NotConnected
        );
        assert_eq!(failure_from(&WaddleError::Timeout), Failure::Unreachable);
        assert_eq!(failure_from(&WaddleError::Transport), Failure::Unreachable);
        assert_eq!(
            failure_from(&WaddleError::InvalidArgument),
            Failure::BadAddress
        );
        assert_eq!(
            failure_from(&WaddleError::Stanza {
                condition: "forbidden".into(),
                text: None
            }),
            Failure::Refused("forbidden".into())
        );
    }

    #[test]
    fn a_space_address_round_trips_through_its_key() {
        let key = key_from(&address("general"));
        assert_eq!(address_of(&key), Some(address("general")));
        assert_eq!(
            address_of(&SpaceKey {
                service: "not a jid".into(),
                node: "x".into()
            }),
            None
        );
    }
}
