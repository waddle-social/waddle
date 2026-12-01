//! What the verbs need from a connection, and where followed Spaces persist.

use std::collections::HashMap;
use std::sync::Mutex;

use jid::BareJid;
use minidom::Element;

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use crate::client::ClientHandle;
use crate::error::ClientResult;
use crate::push::CommandDriver;

use super::types::FollowedSpace;

/// A connection that can send IQs and bare stanzas.
///
/// Like [`CommandDriver`], the futures are deliberately not `Send`, so the
/// wasm driver can implement it too.
pub trait RemoteSpaceDriver: CommandDriver {
    /// Send a stanza without awaiting an answer (a MUC join or leave
    /// presence).
    ///
    /// # Errors
    ///
    /// Fails when the connection is closed.
    fn send_stanza(
        &self,
        stanza: Element,
    ) -> impl std::future::Future<Output = ClientResult<()>> + '_;
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl RemoteSpaceDriver for ClientHandle {
    async fn send_stanza(&self, stanza: Element) -> ClientResult<()> {
        ClientHandle::send_stanza(self, stanza).await
    }
}

/// Durable storage of the Spaces an account follows. The platform
/// implements it (a file, a database); the core calls it after every change
/// and once when it starts. Losing the record only stops the automatic
/// changes: joins and bookmarks are the user's own and live on the server.
pub trait FollowedSpaceStore: Send + Sync {
    /// The Spaces `account` followed when last saved.
    fn load(&self, account: &BareJid) -> Vec<FollowedSpace>;

    /// Replace what is stored for `account`.
    fn save(&self, account: &BareJid, spaces: &[FollowedSpace]);
}

/// A [`FollowedSpaceStore`] that keeps nothing past the process.
#[derive(Debug, Default)]
pub struct MemoryFollowedSpaceStore {
    accounts: Mutex<HashMap<BareJid, Vec<FollowedSpace>>>,
}

impl FollowedSpaceStore for MemoryFollowedSpaceStore {
    fn load(&self, account: &BareJid) -> Vec<FollowedSpace> {
        self.accounts
            .lock()
            .map(|accounts| accounts.get(account).cloned().unwrap_or_default())
            .unwrap_or_default()
    }

    fn save(&self, account: &BareJid, spaces: &[FollowedSpace]) {
        if let Ok(mut accounts) = self.accounts.lock() {
            accounts.insert(account.clone(), spaces.to_vec());
        }
    }
}
