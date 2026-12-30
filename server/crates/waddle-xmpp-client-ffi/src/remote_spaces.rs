//! Browsing another server, and adding or removing its channels, Spaces or
//! everything, over the UniFFI boundary.
//!
//! The behaviour lives in `waddle_xmpp_client::remote_spaces`; this module
//! connects it to a session: it bounds every IQ with the crate's timeout,
//! serialises verbs that change the account's followed Spaces, persists them
//! through the platform's [`WaddleFollowedSpaceStore`], and feeds PubSub
//! notifications from followed Spaces to the [`WaddleRemoteSpaceListener`].

use std::sync::{Arc, Mutex as StdMutex};

use jid::BareJid;
use minidom::Element;
use waddle_xmpp_client::pubsub_event::PubsubEvent;
use waddle_xmpp_client::push::CommandDriver;
use waddle_xmpp_client::remote_spaces::{
    browse_server, FollowedSpace, FollowedSpaceStore, MemoryFollowedSpaceStore, RemoteSpaceDriver,
    RemoteSpaceError, RemoteSpaceEvent, RemoteSpaces, SpaceJoin,
};
use waddle_xmpp_client::{ClientEvent, ClientHandle, ClientResult, LifecycleEvent, MessagingEvent};

use crate::error::client_error_to_waddle;
use crate::messaging_verbs::send_iq_with_timeout;
use crate::remote_spaces_types::{
    WaddleAddOutcome, WaddleFollowedSpace, WaddleFollowedSpaceStore, WaddleRemoteSpaceEvent,
    WaddleRemoteSpaceListener, WaddleRemovalOutcome, WaddleServerListing, WaddleSpaceAddress,
};
use crate::{WaddleClient, WaddleError};

/// The connected handle with every IQ bounded by the fetch-style timeout.
struct TimedHandle(ClientHandle);

impl CommandDriver for TimedHandle {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        send_iq_with_timeout(&self.0, iq).await
    }
}

impl RemoteSpaceDriver for TimedHandle {
    async fn send_stanza(&self, stanza: Element) -> ClientResult<()> {
        self.0.send_stanza(stanza).await
    }
}

/// Adapts the platform's store to the core's.
struct ForeignStore(Box<dyn WaddleFollowedSpaceStore>);

impl FollowedSpaceStore for ForeignStore {
    fn load(&self, account: &BareJid) -> Vec<FollowedSpace> {
        self.0
            .load(account.clone())
            .into_iter()
            .filter_map(WaddleFollowedSpace::into_core)
            .collect()
    }

    fn save(&self, account: &BareJid, spaces: &[FollowedSpace]) {
        self.0.save(
            account.clone(),
            spaces.iter().cloned().map(Into::into).collect(),
        );
    }
}

#[derive(Default)]
struct Inner {
    store: Option<Arc<dyn FollowedSpaceStore>>,
    spaces: Option<Arc<RemoteSpaces>>,
}

/// A client's remote-space state: the record of followed Spaces, and the
/// listener for their changes. The lock around [`Inner`] serialises every
/// verb and notification that changes the record.
#[derive(Default)]
pub(crate) struct RemoteSpaceState {
    inner: tokio::sync::Mutex<Inner>,
    listener: StdMutex<Option<Arc<Box<dyn WaddleRemoteSpaceListener>>>>,
}

impl RemoteSpaceState {
    /// The account's [`RemoteSpaces`], created on first use from the store
    /// the platform set (in memory when it set none).
    fn spaces(inner: &mut Inner, account: &BareJid) -> Arc<RemoteSpaces> {
        if let Some(spaces) = &inner.spaces {
            return Arc::clone(spaces);
        }
        let store = Arc::clone(inner.store.get_or_insert_with(|| {
            Arc::new(MemoryFollowedSpaceStore::default()) as Arc<dyn FollowedSpaceStore>
        }));
        // The nickname rooms are joined under: the account's localpart.
        let nick = account
            .node()
            .map_or_else(|| "waddle".to_owned(), |node| node.as_str().to_owned());
        let spaces = Arc::new(RemoteSpaces::new(account.clone(), nick, store));
        inner.spaces = Some(Arc::clone(&spaces));
        spaces
    }

    fn deliver(&self, events: Vec<RemoteSpaceEvent>) {
        let listener = self
            .listener
            .lock()
            .expect("lock must not be poisoned")
            .clone();
        if let Some(listener) = listener {
            for event in events {
                listener.on_remote_space_event(event.into());
            }
        }
    }

    /// Apply PubSub notifications a session received to the followed Spaces.
    pub(crate) async fn handle_notifications(
        &self,
        handle: ClientHandle,
        account: &BareJid,
        events: &[PubsubEvent],
    ) {
        let mut inner = self.inner.lock().await;
        if inner.spaces.is_none() && inner.store.is_none() {
            // Nothing was ever followed through this client.
            return;
        }
        let spaces = Self::spaces(&mut inner, account);
        if spaces.followed().is_empty() {
            return;
        }
        let driver = TimedHandle(handle);
        let mut changes = Vec::new();
        for event in events {
            changes.extend(spaces.handle_pubsub_event(&driver, event).await);
        }
        drop(inner);
        self.deliver(changes);
    }

    /// Read every followed Space again, for a session that just became
    /// ready after the device was away.
    pub(crate) async fn resync(&self, handle: ClientHandle, account: &BareJid) {
        let mut inner = self.inner.lock().await;
        let spaces = Self::spaces(&mut inner, account);
        if spaces.followed().is_empty() {
            return;
        }
        let changes = spaces.sync_all(&TimedHandle(handle)).await;
        drop(inner);
        self.deliver(changes);
    }
}

fn error_to_waddle(error: &RemoteSpaceError) -> WaddleError {
    match error {
        RemoteSpaceError::Client(error) => client_error_to_waddle(error),
        RemoteSpaceError::InvalidDomain { .. } | _ => WaddleError::InvalidArgument,
    }
}

impl WaddleClient {
    /// The connected handle and the account's remote spaces, with the state
    /// locked until the guard drops.
    async fn remote_spaces_session(
        &self,
    ) -> Result<
        (
            TimedHandle,
            Arc<RemoteSpaces>,
            tokio::sync::MutexGuard<'_, Inner>,
        ),
        WaddleError,
    > {
        let account = self.account_bare_jid()?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let mut inner = self.remote_spaces.inner.lock().await;
        let spaces = RemoteSpaceState::spaces(&mut inner, &account);
        Ok((TimedHandle(handle), spaces, inner))
    }

    /// Bookmarks hold room nicknames and passwords, so XEP-0223 §6 allows
    /// writing them only where the server honours publish-options. Checked
    /// before a verb joins a room, so a refusal never leaves a room joined
    /// but unsaved.
    async fn require_private_bookmarks(&self) -> Result<(), WaddleError> {
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        crate::messaging_verbs::require_publish_options(&self.config.jid, &handle).await
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// Use `store` to persist the Spaces this account follows. Call it
    /// before the first remote-space verb; the record it holds is loaded
    /// then. Without a store the record lasts as long as the process.
    pub async fn set_followed_space_store(&self, store: Box<dyn WaddleFollowedSpaceStore>) {
        let mut inner = self.remote_spaces.inner.lock().await;
        inner.store = Some(Arc::new(ForeignStore(store)));
        inner.spaces = None;
    }

    /// Receive room changes of followed Spaces as they arrive.
    pub fn set_remote_space_listener(&self, listener: Box<dyn WaddleRemoteSpaceListener>) {
        *self
            .remote_spaces
            .listener
            .lock()
            .expect("lock must not be poisoned") = Some(Arc::new(listener));
    }

    /// The Spaces the account follows, as persisted.
    pub async fn followed_spaces(&self) -> Result<Vec<WaddleFollowedSpace>, WaddleError> {
        let account = self.account_bare_jid()?;
        let mut inner = self.remote_spaces.inner.lock().await;
        let spaces = RemoteSpaceState::spaces(&mut inner, &account);
        Ok(spaces.followed().into_iter().map(Into::into).collect())
    }

    /// Browse another server by its domain: its Spaces with their rooms, and
    /// its public rooms that are in no Space. Each room says whether the
    /// server hosts it (`joinable`).
    pub async fn browse_server(&self, domain: String) -> Result<WaddleServerListing, WaddleError> {
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        browse_server(&TimedHandle(handle), &domain)
            .await
            .map(Into::into)
            .map_err(|error| error_to_waddle(&error))
    }

    /// Add one channel: join it and bookmark it with autojoin.
    pub async fn add_channel(
        &self,
        room_jid: String,
        name: Option<String>,
    ) -> Result<(), WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        self.require_private_bookmarks().await?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .add_channel(&driver, &room, name.as_deref())
            .await
            .map_err(|error| client_error_to_waddle(&error))
    }

    /// Follow a Space. With `join_rooms` its rooms the server hosts are
    /// joined too, and rooms it adds later; without, rooms are only
    /// recorded. A subscription is not a room grant, so each room is its own
    /// join, decided by its host.
    pub async fn follow_space(
        &self,
        space: WaddleSpaceAddress,
        name: Option<String>,
        join_rooms: bool,
    ) -> Result<WaddleAddOutcome, WaddleError> {
        let address = space.to_core()?;
        let join = if join_rooms {
            SpaceJoin::AllRooms
        } else {
            SpaceJoin::FollowOnly
        };
        if join_rooms {
            self.require_private_bookmarks().await?;
        }
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .follow_space(&driver, &address, name.as_deref(), join)
            .await
            .map(Into::into)
            .map_err(|error| client_error_to_waddle(&error))
    }

    /// Add a Space and its rooms: follow it and join every room its server
    /// hosts.
    pub async fn add_space(
        &self,
        space: WaddleSpaceAddress,
        name: Option<String>,
    ) -> Result<WaddleAddOutcome, WaddleError> {
        self.follow_space(space, name, true).await
    }

    /// Stop following a Space. Its rooms stay joined and bookmarked.
    pub async fn unfollow_space(&self, space: WaddleSpaceAddress) -> Result<(), WaddleError> {
        let address = space.to_core()?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .unfollow_space(&driver, &address)
            .await
            .map_err(|error| client_error_to_waddle(&error))
    }

    /// Add everything a server lists: follow every public Space, join the
    /// rooms the server hosts, and join its public rooms that are in no
    /// Space.
    pub async fn add_everything(&self, domain: String) -> Result<WaddleAddOutcome, WaddleError> {
        self.require_private_bookmarks().await?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .add_everything(&driver, &domain)
            .await
            .map(Into::into)
            .map_err(|error| error_to_waddle(&error))
    }

    /// Remove one channel: leave it and delete its bookmark.
    pub async fn remove_channel(&self, room_jid: String) -> Result<(), WaddleError> {
        let room = self.require_bare_jid(&room_jid)?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .remove_channel(&driver, &room)
            .await
            .map_err(|error| client_error_to_waddle(&error))
    }

    /// Remove a Space: unsubscribe, leave its rooms and delete their
    /// bookmarks.
    pub async fn remove_space(
        &self,
        space: WaddleSpaceAddress,
    ) -> Result<WaddleRemovalOutcome, WaddleError> {
        let address = space.to_core()?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        Ok(spaces.remove_space(&driver, &address).await.into())
    }

    /// Remove a whole server: every Space followed from it and every room
    /// bookmarked on it.
    pub async fn remove_server(&self, domain: String) -> Result<WaddleRemovalOutcome, WaddleError> {
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .remove_server(&driver, &domain)
            .await
            .map(Into::into)
            .map_err(|error| error_to_waddle(&error))
    }

    /// Read a followed Space again and apply what changed since it was last
    /// applied. A reading that lists no rooms removes none. The changes are
    /// returned, not sent to the listener.
    pub async fn sync_space(
        &self,
        space: WaddleSpaceAddress,
    ) -> Result<Vec<WaddleRemoteSpaceEvent>, WaddleError> {
        let address = space.to_core()?;
        let (driver, spaces, _guard) = self.remote_spaces_session().await?;
        spaces
            .sync_space(&driver, &address)
            .await
            .map(|events| events.into_iter().map(Into::into).collect())
            .map_err(|error| client_error_to_waddle(&error))
    }
}

/// Hand a session event to the remote-space state when it concerns followed
/// Spaces: PubSub notifications, and the session becoming ready. The work
/// runs on its own task so the event loop never waits on the network.
pub(crate) fn observe_event(
    state: &Arc<RemoteSpaceState>,
    handle: &ClientHandle,
    account: &str,
    event: &ClientEvent,
) {
    let Ok(account) = account.parse::<BareJid>() else {
        return;
    };
    match event {
        ClientEvent::Lifecycle(LifecycleEvent::SessionReady(_)) => {
            let (state, handle) = (Arc::clone(state), handle.clone());
            tokio::spawn(async move { state.resync(handle, &account).await });
        }
        ClientEvent::Messaging(MessagingEvent::Message(message))
            if !message.pubsub_events.is_empty() =>
        {
            let (state, handle) = (Arc::clone(state), handle.clone());
            let notifications = message.pubsub_events.clone();
            tokio::spawn(async move {
                state
                    .handle_notifications(handle, &account, &notifications)
                    .await;
            });
        }
        _ => {}
    }
}
