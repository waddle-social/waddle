//! Per-account profile write lock.
//!
//! The OIDC publish chain and a client's vCard write both read the
//! stored vCard surfaces and write them back: the chain to refresh the
//! identity-provider-owned name and picture, the client to change the
//! fields it owns. Holding one mutex per account across each
//! read-modify-write keeps either side from writing back a stale copy
//! of the other's fields.

use std::sync::Arc;

use dashmap::DashMap;
use jid::BareJid;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::server::routes::websocket::WebSocketState;

/// Per-`BareJid` mutex set serializing profile read-modify-writes.
/// The OIDC publish chain and the client vCard write handlers acquire
/// the same mutex by `BareJid` so they cannot interleave.
///
/// Entries are inserted on first acquire and **removed when the last
/// in-flight guard for that JID drops**, so the map stays bounded by
/// the number of *currently-contended* JIDs rather than growing to
/// the lifetime set of users ever seen. See [`ProfileLockGuard::drop`]
/// for the eviction protocol.
#[derive(Debug, Default)]
pub struct ProfileLockMap {
    inner: DashMap<BareJid, Arc<Mutex<()>>>,
}

impl ProfileLockMap {
    pub fn new() -> Self {
        Self {
            inner: DashMap::new(),
        }
    }

    /// Number of JIDs currently holding or waiting on an entry.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Acquire the per-(`BareJid`) profile mutex against `self`,
    /// returning a [`ProfileLockGuard`] that evicts the map entry on
    /// drop when no other acquirer is in flight. Public so call sites
    /// holding an `Arc<ProfileLockMap>` directly (e.g. tests) can use
    /// the same eviction-aware path as
    /// [`acquire_profile_lock`].
    pub async fn acquire(self: &Arc<Self>, jid: &BareJid) -> ProfileLockGuard {
        let mutex = self
            .inner
            .entry(jid.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let guard = mutex.lock_owned().await;
        ProfileLockGuard {
            guard: Some(guard),
            map: Arc::clone(self),
            jid: jid.clone(),
        }
    }
}

/// Owned guard returned by [`acquire_profile_lock`]. On drop, releases
/// the per-JID mutex AND evicts the map entry iff no other acquirer
/// is currently holding or waiting on it (detected via
/// `Arc::strong_count == 1`, i.e. the map's own reference).
pub struct ProfileLockGuard {
    // Field order matters: `guard` drops before `map`/`jid`, so the
    // mutex is released and the per-acquirer `Arc<Mutex<()>>` clone is
    // dropped *before* we attempt the strong-count check in our own
    // Drop impl below.
    guard: Option<OwnedMutexGuard<()>>,
    map: Arc<ProfileLockMap>,
    jid: BareJid,
}

impl Drop for ProfileLockGuard {
    fn drop(&mut self) {
        // Release the mutex + the acquirer's `Arc<Mutex<()>>` clone first.
        self.guard.take();

        // `remove_if` holds the shard write lock for `self.jid` during
        // the callback, so no concurrent `acquire` can observe / clone
        // the Arc between our strong-count read and the removal. While
        // we hold that lock:
        //
        // - `strong_count == 1` → only the map holds the Arc; nobody
        //   else is acquiring or waiting → safe to evict.
        // - `strong_count > 1`  → at least one other acquirer cloned
        //   the Arc out of the map; keep the entry so they continue to
        //   serialize through the same mutex.
        self.map
            .inner
            .remove_if(&self.jid, |_, mutex| Arc::strong_count(mutex) == 1);
    }
}

/// Acquire the per-(`BareJid`) profile mutex. The guard's `Drop`
/// evicts the map entry when no other acquirer is in flight.
pub async fn acquire_profile_lock(state: &WebSocketState, jid: &BareJid) -> ProfileLockGuard {
    state.deps.protocol.profile_locks.acquire(jid).await
}

#[cfg(test)]
mod lock_map_tests {
    use super::*;

    fn jid(local: &str) -> BareJid {
        format!("{local}@waddle.test").parse().expect("valid jid")
    }

    #[tokio::test]
    async fn entry_is_evicted_after_solo_guard_drops() {
        let map = Arc::new(ProfileLockMap::new());
        let alice = jid("alice");
        {
            let _guard = map.acquire(&alice).await;
            assert_eq!(map.len(), 1, "entry exists while guard is held");
        }
        assert_eq!(
            map.len(),
            0,
            "entry MUST be evicted once the last guard drops"
        );
    }

    #[tokio::test]
    async fn entry_survives_while_a_second_acquirer_is_waiting() {
        let map = Arc::new(ProfileLockMap::new());
        let alice = jid("alice");

        let first = map.acquire(&alice).await;
        assert_eq!(map.len(), 1);

        // Second acquire blocks on the held mutex, but the map entry must
        // remain because two acquirers are now sharing the same Arc.
        let map_for_task = Arc::clone(&map);
        let alice_for_task = alice.clone();
        let task = tokio::spawn(async move { map_for_task.acquire(&alice_for_task).await });

        // Give the task a chance to clone the Arc out of the map and
        // start waiting on the mutex.
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        drop(first);
        // First-guard drop must NOT evict — the spawned task is still
        // waiting on the same mutex.
        let second = task.await.expect("spawned acquire panicked");
        assert_eq!(
            map.len(),
            1,
            "entry MUST survive while a follower is still holding the guard"
        );
        drop(second);
        assert_eq!(
            map.len(),
            0,
            "entry MUST be evicted once the last follower drops"
        );
    }

    #[tokio::test]
    async fn distinct_jids_do_not_share_eviction() {
        let map = Arc::new(ProfileLockMap::new());
        let alice = jid("alice");
        let bob = jid("bob");

        let alice_guard = map.acquire(&alice).await;
        let bob_guard = map.acquire(&bob).await;
        assert_eq!(map.len(), 2);

        drop(alice_guard);
        assert_eq!(map.len(), 1, "dropping alice MUST NOT evict bob");
        drop(bob_guard);
        assert_eq!(map.len(), 0);
    }
}
