//! The verbs: add and remove a channel, a Space or a whole server, follow and
//! unfollow a Space, and keep followed Spaces in sync.

use std::sync::{Arc, Mutex};

use jid::{BareJid, DomainRef};

use crate::discovery::ids::next_id;
use crate::error::ClientResult;
use crate::pubsub::{
    build_pubsub_subscribe_iq, build_pubsub_unsubscribe_iq, parse_pubsub_subscribe_result,
};
use crate::pubsub_event::PubsubEvent;

use super::address::{parse_server_domain, room_is_hosted_by, server_domain, SpaceAddress};
use super::bookmarks::{is_no_subscription_left, send_join, send_leave, BookmarkBook};
use super::browse::browse_server;
use super::driver::{FollowedSpaceStore, RemoteSpaceDriver};
use super::error::RemoteSpaceError;
use super::space_read::fetch_space_rooms;
use super::sync::{apply_change, diff_space_rooms, space_room_change};
use super::types::{
    AddOutcome, FollowedRoom, FollowedSpace, Joined, RemoteSpaceEvent, RemovalOutcome, SpaceJoin,
};

/// What [`RemoteSpaces::follow_inner`] follows and how.
struct FollowRequest<'a> {
    address: &'a SpaceAddress,
    name: Option<&'a str>,
    join: SpaceJoin,
    /// The rooms already read (by browsing); `None` reads them.
    known_rooms: Option<Vec<FollowedRoom>>,
}

/// The Spaces and rooms an account took from other servers.
///
/// Holds the persisted record of followed Spaces and runs the verbs against
/// whichever connection the caller passes in, so it survives reconnects. The
/// caller serialises calls that change the same account.
pub struct RemoteSpaces {
    account: BareJid,
    nick: String,
    store: Arc<dyn FollowedSpaceStore>,
    followed: Mutex<Vec<FollowedSpace>>,
}

impl RemoteSpaces {
    /// Start with what `store` holds for `account`. `nick` is the occupant
    /// nickname used for rooms whose bookmark carries none.
    #[must_use]
    pub fn new(account: BareJid, nick: String, store: Arc<dyn FollowedSpaceStore>) -> Self {
        let followed = store.load(&account);
        Self {
            account,
            nick,
            store,
            followed: Mutex::new(followed),
        }
    }

    /// The Spaces the account follows.
    #[must_use]
    pub fn followed(&self) -> Vec<FollowedSpace> {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<FollowedSpace>> {
        self.followed.lock().expect("lock must not be poisoned")
    }

    fn find(&self, address: &SpaceAddress) -> Option<FollowedSpace> {
        self.lock()
            .iter()
            .find(|space| &space.address == address)
            .cloned()
    }

    /// Change the record and persist it.
    fn update<R>(&self, change: impl FnOnce(&mut Vec<FollowedSpace>) -> R) -> R {
        let mut followed = self.lock();
        let result = change(&mut followed);
        self.store.save(&self.account, &followed);
        result
    }

    fn put(&self, space: FollowedSpace) {
        self.update(|followed| {
            match followed
                .iter_mut()
                .find(|candidate| candidate.address == space.address)
            {
                Some(existing) => *existing = space,
                None => followed.push(space),
            }
        });
    }

    fn drop_space(&self, address: &SpaceAddress) {
        self.update(|followed| followed.retain(|space| &space.address != address));
    }

    // ── Channels ─────────────────────────────────────────────────────────

    /// Add one channel: join it, then bookmark it with autojoin (XEP-0402)
    /// so the account's other clients list and rejoin it. The join is the
    /// room host's decision and answers later as the room's presence.
    ///
    /// Where the bookmark cannot be saved (a server that does not honour
    /// publish-options, XEP-0223 §6, or a failed write), the room stays
    /// joined and [`Joined::NotSaved`] says other devices will not list it.
    ///
    /// # Errors
    ///
    /// The client error when the join cannot be sent.
    pub async fn add_channel<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        room: &BareJid,
        name: Option<&str>,
    ) -> ClientResult<Joined> {
        let mut book = BookmarkBook::default();
        self.join_and_bookmark(driver, &mut book, room, name).await
    }

    /// Remove one channel: leave it and delete its bookmark. The room and
    /// the user's access to it are not changed. A Space that still lists it
    /// does not bring it back: the Space's listing was already applied.
    ///
    /// # Errors
    ///
    /// The client error when the leave cannot be sent or the bookmark cannot
    /// be deleted.
    pub async fn remove_channel<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        room: &BareJid,
    ) -> ClientResult<()> {
        let mut book = BookmarkBook::default();
        self.leave_and_unbookmark(driver, &mut book, room).await
    }

    async fn join_and_bookmark<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        room: &BareJid,
        name: Option<&str>,
    ) -> ClientResult<Joined> {
        let nick = book
            .nick(driver, room)
            .await?
            .unwrap_or_else(|| self.nick.clone());
        send_join(driver, room, &nick).await?;
        // The join is sent: saving the bookmark is a separate step that may
        // fail without undoing it.
        Ok(match book.save_autojoin(driver, room, name).await {
            Ok(()) => Joined::Saved,
            Err(_) => Joined::NotSaved,
        })
    }

    async fn leave_and_unbookmark<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        room: &BareJid,
    ) -> ClientResult<()> {
        let nick = book
            .nick(driver, room)
            .await?
            .unwrap_or_else(|| self.nick.clone());
        send_leave(driver, room, &nick).await?;
        book.remove(driver, room).await
    }

    /// Join each room in `rooms` the Space's server hosts, leaving the rest
    /// alone. A room already joined in this run is not joined twice.
    async fn join_hosted<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        server: &DomainRef,
        rooms: &[FollowedRoom],
        outcome: &mut AddOutcome,
    ) {
        for room in rooms {
            if outcome.joined.contains(&room.jid)
                || outcome.joined_unsaved.contains(&room.jid)
                || outcome.failed.contains(&room.jid)
            {
                continue;
            }
            if !room_is_hosted_by(&room.jid, server) {
                if !outcome.other_server.contains(&room.jid) {
                    outcome.other_server.push(room.jid.clone());
                }
                continue;
            }
            match self
                .join_and_bookmark(driver, book, &room.jid, room.name.as_deref())
                .await
            {
                Ok(Joined::Saved) => outcome.joined.push(room.jid.clone()),
                Ok(Joined::NotSaved) => outcome.joined_unsaved.push(room.jid.clone()),
                Err(_) => outcome.failed.push(room.jid.clone()),
            }
        }
    }

    // ── Spaces ───────────────────────────────────────────────────────────

    /// Follow a Space: subscribe to it (XEP-0060 §6.1), record it, and, for
    /// [`SpaceJoin::AllRooms`], join the rooms its server hosts. A
    /// subscription is not a room grant (XEP-0503), so each room is its own
    /// join, bookmarked with autojoin. Rooms the Space lists on another
    /// server are recorded but never joined.
    ///
    /// `name` is the title shown until the Space is read again.
    ///
    /// # Errors
    ///
    /// The client error when the host refuses the subscription or the
    /// connection fails; nothing is recorded then. Failing to read the
    /// Space's rooms afterwards is not an error: the Space is followed with
    /// no rooms recorded and the next [`RemoteSpaces::sync_space`] adds them.
    pub async fn follow_space<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
        name: Option<&str>,
        join: SpaceJoin,
    ) -> ClientResult<AddOutcome> {
        let mut book = BookmarkBook::default();
        let mut outcome = AddOutcome::default();
        let request = FollowRequest {
            address,
            name,
            join,
            known_rooms: None,
        };
        self.follow_inner(driver, &mut book, request, &mut outcome)
            .await?;
        Ok(outcome)
    }

    /// Add a Space and its rooms: [`RemoteSpaces::follow_space`] with every
    /// hosted room joined.
    ///
    /// # Errors
    ///
    /// As [`RemoteSpaces::follow_space`].
    pub async fn add_space<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
        name: Option<&str>,
    ) -> ClientResult<AddOutcome> {
        self.follow_space(driver, address, name, SpaceJoin::AllRooms)
            .await
    }

    async fn follow_inner<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        request: FollowRequest<'_>,
        outcome: &mut AddOutcome,
    ) -> ClientResult<()> {
        let FollowRequest {
            address,
            name,
            join,
            known_rooms,
        } = request;
        let iq = build_pubsub_subscribe_iq(
            &format!("space-subscribe-{}", next_id()),
            &address.service,
            address.node.as_str(),
            &self.account,
        );
        let reply = driver.send_iq(iq).await?;
        let subscription_id = parse_pubsub_subscribe_result(&reply).and_then(|sub| sub.subid);
        let rooms = match known_rooms {
            Some(rooms) => rooms,
            None => fetch_space_rooms(driver, address).await.unwrap_or_default(),
        };
        let existing_name = self.find(address).and_then(|space| space.name);
        self.put(FollowedSpace {
            address: address.clone(),
            name: name.map(str::to_owned).or(existing_name),
            subscription_id,
            rooms: rooms.clone(),
            join_new: join == SpaceJoin::AllRooms,
        });
        outcome.followed.push(address.clone());
        if join == SpaceJoin::AllRooms {
            let server = address.service.domain().to_owned();
            self.join_hosted(driver, book, &server, &rooms, outcome)
                .await;
        }
        Ok(())
    }

    /// Stop following a Space: end the subscription and forget the record.
    /// The rooms stay joined and bookmarked; they are ordinary channels now.
    /// A host that has no subscription left to end counts as done.
    ///
    /// # Errors
    ///
    /// The client error when the host refuses or cannot be reached; the
    /// Space stays recorded so the unfollow can be tried again.
    pub async fn unfollow_space<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
    ) -> ClientResult<()> {
        self.end_subscription(driver, address).await?;
        self.drop_space(address);
        Ok(())
    }

    async fn end_subscription<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
    ) -> ClientResult<()> {
        let subscription_id = self.find(address).and_then(|space| space.subscription_id);
        let iq = build_pubsub_unsubscribe_iq(
            &format!("space-unsubscribe-{}", next_id()),
            &address.service,
            address.node.as_str(),
            &self.account,
            subscription_id.as_deref(),
        );
        match driver.send_iq(iq).await {
            Ok(_) => Ok(()),
            Err(error) if is_no_subscription_left(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Remove a Space: unsubscribe, leave its rooms and delete their
    /// bookmarks. When the host cannot be told, the Space is no longer
    /// followed here regardless and is reported in
    /// [`RemovalOutcome::unsubscribe_failed`].
    pub async fn remove_space<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
    ) -> RemovalOutcome {
        let mut book = BookmarkBook::default();
        let mut outcome = RemovalOutcome::default();
        self.remove_space_inner(driver, &mut book, address, &mut outcome)
            .await;
        outcome
    }

    async fn remove_space_inner<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        address: &SpaceAddress,
        outcome: &mut RemovalOutcome,
    ) {
        let record = self.find(address);
        if self.end_subscription(driver, address).await.is_err() {
            outcome.unsubscribe_failed.push(address.clone());
        }
        // The record goes first, so a notification that arrives meanwhile
        // changes nothing.
        self.drop_space(address);
        outcome.unfollowed.push(address.clone());
        let server = address.service.domain().to_owned();
        for room in record.iter().flat_map(|space| &space.rooms) {
            let bookmarked = book.contains(driver, &room.jid).await.unwrap_or(false);
            if !bookmarked && !room_is_hosted_by(&room.jid, &server) {
                continue;
            }
            self.drop_room(driver, book, &room.jid, outcome).await;
        }
    }

    async fn drop_room<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        book: &mut BookmarkBook,
        room: &BareJid,
        outcome: &mut RemovalOutcome,
    ) {
        if outcome.removed.contains(room) {
            return;
        }
        match self.leave_and_unbookmark(driver, book, room).await {
            Ok(()) => outcome.removed.push(room.clone()),
            Err(_) => outcome.failed.push(room.clone()),
        }
    }

    // ── Servers ──────────────────────────────────────────────────────────

    /// Add everything a server lists: every public Space with its hosted
    /// rooms, and its public rooms that are in no Space. Like joining a
    /// Discord server. Each room is its own join, decided by its host.
    ///
    /// # Errors
    ///
    /// The error of [`browse_server`]. Spaces and rooms that fail are in
    /// [`AddOutcome::failed`], not an error.
    pub async fn add_everything<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        domain: &str,
    ) -> Result<AddOutcome, RemoteSpaceError> {
        let listing = browse_server(driver, domain).await?;
        let server = listing.services.domain.clone();
        let mut book = BookmarkBook::default();
        let mut outcome = AddOutcome::default();
        for space in &listing.spaces {
            let rooms = space.rooms.as_ref().map(|rooms| {
                rooms
                    .iter()
                    .map(|room| FollowedRoom {
                        jid: room.jid.clone(),
                        name: room.name.clone(),
                    })
                    .collect()
            });
            let request = FollowRequest {
                address: &space.address,
                name: space.title.as_deref(),
                join: SpaceJoin::AllRooms,
                known_rooms: rooms,
            };
            let followed = self
                .follow_inner(driver, &mut book, request, &mut outcome)
                .await;
            if followed.is_err() {
                let unjoined: Vec<BareJid> = space
                    .rooms
                    .iter()
                    .flatten()
                    .filter(|room| room.joinable())
                    .map(|room| room.jid.clone())
                    .filter(|jid| !outcome.failed.contains(jid))
                    .collect();
                outcome.failed.extend(unjoined);
            }
        }
        let loose: Vec<FollowedRoom> = listing
            .loose_rooms
            .iter()
            .map(|room| FollowedRoom {
                jid: room.jid.clone(),
                name: room.name.clone(),
            })
            .collect();
        self.join_hosted(driver, &mut book, &server, &loose, &mut outcome)
            .await;
        Ok(outcome)
    }

    /// Remove a whole server: every Space followed from it, and every room
    /// the account bookmarked on it.
    ///
    /// # Errors
    ///
    /// [`RemoteSpaceError::InvalidDomain`] when `domain` is not a domain, or
    /// the client error when the account's bookmarks cannot be read.
    pub async fn remove_server<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        domain: &str,
    ) -> Result<RemovalOutcome, RemoteSpaceError> {
        let server = parse_server_domain(domain)?;
        let mut book = BookmarkBook::default();
        let mut outcome = RemovalOutcome::default();
        let spaces: Vec<SpaceAddress> = self
            .lock()
            .iter()
            .filter(|space| server_domain(space.address.service.domain()) == server_domain(&server))
            .map(|space| space.address.clone())
            .collect();
        for address in &spaces {
            self.remove_space_inner(driver, &mut book, address, &mut outcome)
                .await;
        }
        for room in book.rooms(driver).await? {
            if room_is_hosted_by(&room, &server) {
                self.drop_room(driver, &mut book, &room, &mut outcome).await;
            }
        }
        Ok(outcome)
    }

    // ── Sync ─────────────────────────────────────────────────────────────

    /// Read a followed Space again and apply what changed since it was last
    /// applied. A reading that lists no rooms removes none: a Space that
    /// lists nothing for a moment must not empty the user's list.
    ///
    /// # Errors
    ///
    /// The client error when the Space cannot be read.
    pub async fn sync_space<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
    ) -> ClientResult<Vec<RemoteSpaceEvent>> {
        let listed = fetch_space_rooms(driver, address).await?;
        Ok(self.apply_listing(driver, address, listed, false).await)
    }

    /// [`RemoteSpaces::sync_space`] for every followed Space, for a device
    /// that was away. A Space that cannot be read is skipped.
    pub async fn sync_all<D: RemoteSpaceDriver>(&self, driver: &D) -> Vec<RemoteSpaceEvent> {
        let addresses: Vec<SpaceAddress> = self
            .lock()
            .iter()
            .map(|space| space.address.clone())
            .collect();
        let mut events = Vec::new();
        for address in addresses {
            if let Ok(space_events) = self.sync_space(driver, &address).await {
                events.extend(space_events);
            }
        }
        events
    }

    /// Apply a PubSub notification from a followed Space: published rooms
    /// appear (joined when the user chose that), retracted ones are left and
    /// their bookmarks deleted, renamed ones take the new name. Notifications
    /// from other nodes, and ones that change nothing, yield no events.
    pub async fn handle_pubsub_event<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        event: &PubsubEvent,
    ) -> Vec<RemoteSpaceEvent> {
        let Some(change) = space_room_change(event) else {
            return Vec::new();
        };
        let Some(space) = self.find(&change.space) else {
            return Vec::new();
        };
        let next = apply_change(&space.rooms, &change);
        self.apply_listing(driver, &change.space, next, true).await
    }

    /// Bring the account's rooms in line with `listed`, the Space's listing.
    /// The record is updated first, so the same change told twice does
    /// nothing the second time.
    async fn apply_listing<D: RemoteSpaceDriver>(
        &self,
        driver: &D,
        address: &SpaceAddress,
        listed: Vec<FollowedRoom>,
        trust_empty: bool,
    ) -> Vec<RemoteSpaceEvent> {
        let Some(space) = self.find(address) else {
            return Vec::new();
        };
        let mut diff = diff_space_rooms(&space.rooms, &listed);
        if listed.is_empty() && !trust_empty {
            diff.removed.clear();
        }
        if diff.is_empty() {
            return Vec::new();
        }
        let next: Vec<FollowedRoom> = space
            .rooms
            .iter()
            .filter(|room| !diff.removed.contains(&room.jid))
            .map(|room| {
                diff.renamed
                    .iter()
                    .find(|renamed| renamed.jid == room.jid)
                    .unwrap_or(room)
                    .clone()
            })
            .chain(diff.added.iter().cloned())
            .collect();
        self.put(FollowedSpace {
            rooms: next,
            ..space.clone()
        });

        let mut book = BookmarkBook::default();
        let mut events = Vec::new();
        for room in &diff.removed {
            let mut removal = RemovalOutcome::default();
            self.drop_room(driver, &mut book, room, &mut removal).await;
            events.push(RemoteSpaceEvent::RoomRemoved {
                space: address.clone(),
                room: room.clone(),
            });
        }
        for room in &diff.renamed {
            if book.contains(driver, &room.jid).await.unwrap_or(false) {
                // A bookmark that cannot be rewritten keeps its old name;
                // the Space's name is still reported.
                let _ = book.rename(driver, &room.jid, room.name.as_deref()).await;
            }
            events.push(RemoteSpaceEvent::RoomRenamed {
                space: address.clone(),
                room: room.jid.clone(),
                name: room.name.clone(),
            });
        }
        let server = address.service.domain().to_owned();
        for room in &diff.added {
            // Joined, saved or not: the room is open on this device.
            let joined = space.join_new
                && room_is_hosted_by(&room.jid, &server)
                && self
                    .join_and_bookmark(driver, &mut book, &room.jid, room.name.as_deref())
                    .await
                    .is_ok();
            events.push(RemoteSpaceEvent::RoomAdded {
                space: address.clone(),
                room: room.jid.clone(),
                name: room.name.clone(),
                joined,
            });
        }
        events
    }
}
