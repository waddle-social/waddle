//! Display names of local accounts, as the identity provider last gave them.
//!
//! `users.display_name` is refreshed from the provider's `name` claim on
//! every sign-in. The server stamps it as an XEP-0172 `<nick/>` on the
//! messages and room presence it carries for the account, so clients show
//! people by name without a vCard fetch per JID. Stamping reads this cache,
//! never the database per stanza: a name changes only at sign-in, when the
//! sign-in path records it here, and an entry this node did not see change
//! is re-read once [`ENTRY_TTL`] has passed.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jid::BareJid;
use kameo::actor::ActorRef;
use lru::LruCache;
use tracing::warn;

use crate::db::actor::{DbActor, DbQuery};
use crate::db::{row_value, Value, ValueExt};
use crate::permissions::host_grant::StreamEvidence;
use crate::s2s::route::RemotePrincipal;

/// Accounts whose names stay cached. A miss costs one read.
const CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(16_384).expect("non-zero capacity");

/// How long a name read from the database is used before it is read again.
/// It bounds how long another node keeps showing a name changed by a
/// sign-in it did not handle.
const ENTRY_TTL: Duration = Duration::from_secs(300);

/// Remote accounts whose self-announced name is remembered.
const REMOTE_CAPACITY: NonZeroUsize = NonZeroUsize::new(4_096).expect("non-zero capacity");

/// How long a remote account's announced name is used without being
/// announced again. A remote occupant's join and every presence update
/// refresh it, so an active occupant never lapses.
const REMOTE_TTL: Duration = Duration::from_secs(3_600);

/// The longest name remembered for a remote account, in characters. The
/// name is the remote server's word, not an identity-provider claim of this
/// deployment, so it is bounded here.
const REMOTE_NAME_MAX_CHARS: usize = 128;

/// Accounts read per query when a room replays many occupants at once.
const LOOKUP_CHUNK: usize = 256;

#[derive(Clone)]
struct CachedName {
    name: Option<String>,
    read_at: Instant,
}

/// Process-wide cache of local accounts' display names, keyed by bare JID.
///
/// An account without a `users` row (a native account, a remote JID, a
/// room) caches as having no name, so it costs one read per
/// [`ENTRY_TTL`] like any other.
pub struct AccountDisplayNames {
    db: ActorRef<DbActor>,
    entries: Mutex<LruCache<BareJid, CachedName>>,
    /// Names remote accounts announced through the S2S stream of their own
    /// domain. Kept apart from `entries`, which mirror the `users` table.
    remote: Mutex<LruCache<BareJid, CachedName>>,
}

impl AccountDisplayNames {
    pub fn new(db: ActorRef<DbActor>) -> Self {
        Self {
            db,
            entries: Mutex::new(LruCache::new(CACHE_CAPACITY)),
            remote: Mutex::new(LruCache::new(REMOTE_CAPACITY)),
        }
    }

    /// Remember the XEP-0172 name the remote account `principal` announced
    /// for itself in a room, and return whether one was kept.
    ///
    /// A [`RemotePrincipal`] is built only from the inbound S2S stream that
    /// authenticated the domain of its address, so a name is only ever
    /// accepted from the stream of the account's own domain; no stream can
    /// name an account of another domain. Principals of another tenant this
    /// process hosts are no remote accounts and are not remembered.
    ///
    /// The name is normalised like a client's input: surrounding whitespace
    /// removed and capped at [`REMOTE_NAME_MAX_CHARS`]. A blank name is
    /// ignored and leaves what was remembered as it was.
    pub fn record_remote(&self, principal: &RemotePrincipal, raw: &str) -> bool {
        if StreamEvidence::of(principal).is_co_hosted() {
            return false;
        }
        let capped: String = raw.trim().chars().take(REMOTE_NAME_MAX_CHARS).collect();
        let Some(name) = normalize_display_name(&capped) else {
            return false;
        };
        self.lock_remote().put(
            principal.account().as_bare_jid().clone(),
            CachedName {
                name: Some(name),
                read_at: Instant::now(),
            },
        );
        true
    }

    /// The name `account` announced for itself over its own domain's
    /// stream, while it is fresh.
    pub fn remote_name(&self, account: &BareJid) -> Option<String> {
        let mut remote = self.lock_remote();
        let fresh = remote
            .get(account)
            .filter(|entry| entry.read_at.elapsed() < REMOTE_TTL)
            .and_then(|entry| entry.name.clone());
        if fresh.is_none() {
            remote.pop(account);
        }
        fresh
    }

    /// The display name of `account`, if it has one.
    pub async fn resolve(&self, account: &BareJid) -> Option<String> {
        if let Some(name) = self.remote_name(account) {
            return Some(name);
        }
        if let Some(cached) = self.cached(account) {
            return cached;
        }
        self.read_and_cache(std::slice::from_ref(account))
            .await
            .remove(account)
            .flatten()
    }

    /// The display names of those `accounts` that have one, with at most one
    /// read per [`LOOKUP_CHUNK`] uncached accounts.
    pub async fn resolve_many<'a>(
        &self,
        accounts: impl IntoIterator<Item = &'a BareJid>,
    ) -> HashMap<BareJid, String> {
        let mut names = HashMap::new();
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for account in accounts {
            if !seen.insert(account) {
                continue;
            }
            if let Some(name) = self.remote_name(account) {
                names.insert(account.clone(), name);
                continue;
            }
            match self.cached(account) {
                Some(Some(name)) => {
                    names.insert(account.clone(), name);
                }
                Some(None) => {}
                None => missing.push(account.clone()),
            }
        }
        for chunk in missing.chunks(LOOKUP_CHUNK) {
            names.extend(
                self.read_and_cache(chunk)
                    .await
                    .into_iter()
                    .filter_map(|(account, name)| Some((account, name?))),
            );
        }
        names
    }

    /// Record the name a sign-in just gave `account`, so this node stamps it
    /// from the next stanza on.
    pub fn record(&self, account: &BareJid, name: Option<&str>) {
        self.insert(account.clone(), name.and_then(normalize_display_name));
    }

    /// Drop what is known of `account`; the next stanza reads it again.
    pub fn forget(&self, account: &BareJid) {
        self.lock().pop(account);
    }

    /// `Some(name)` when a fresh entry exists, `None` when it must be read.
    fn cached(&self, account: &BareJid) -> Option<Option<String>> {
        let mut entries = self.lock();
        let fresh = entries
            .get(account)
            .filter(|entry| entry.read_at.elapsed() < ENTRY_TTL)
            .map(|entry| entry.name.clone());
        if fresh.is_none() {
            entries.pop(account);
        }
        fresh
    }

    /// Read `accounts` from the database and cache what was read, including
    /// that an account has no name. A failed read is not cached.
    async fn read_and_cache(&self, accounts: &[BareJid]) -> HashMap<BareJid, Option<String>> {
        let Some(rows) = self.read(accounts).await else {
            return HashMap::new();
        };
        let mut names: HashMap<BareJid, Option<String>> = accounts
            .iter()
            .map(|account| (account.clone(), None))
            .collect();
        for (account, name) in rows {
            if let Some(slot) = names.get_mut(&account) {
                *slot = name;
            }
        }
        for (account, name) in &names {
            self.insert(account.clone(), name.clone());
        }
        names
    }

    async fn read(&self, accounts: &[BareJid]) -> Option<Vec<(BareJid, Option<String>)>> {
        if accounts.is_empty() {
            return Some(Vec::new());
        }
        let placeholders = vec!["?"; accounts.len()].join(", ");
        let rows = self
            .db
            .ask(DbQuery {
                sql: format!("SELECT jid, display_name FROM users WHERE jid IN ({placeholders})"),
                params: accounts
                    .iter()
                    .map(|account| Value::from(account.to_string()))
                    .collect(),
            })
            .await
            .map_err(|error| warn!(%error, "display name lookup failed"))
            .ok()?;
        Some(
            rows.iter()
                .filter_map(|row| {
                    let account = row_value(row, 0)
                        .and_then(ValueExt::as_string)
                        .ok()?
                        .parse::<BareJid>()
                        .ok()?;
                    let name = row_value(row, 1)
                        .and_then(ValueExt::as_optional_string)
                        .ok()?
                        .as_deref()
                        .and_then(normalize_display_name);
                    Some((account, name))
                })
                .collect(),
        )
    }

    fn insert(&self, account: BareJid, name: Option<String>) {
        self.lock().put(
            account,
            CachedName {
                name,
                read_at: Instant::now(),
            },
        );
    }

    fn lock_remote(&self) -> std::sync::MutexGuard<'_, LruCache<BareJid, CachedName>> {
        self.remote
            .lock()
            .expect("remote display name cache lock poisoned")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LruCache<BareJid, CachedName>> {
        self.entries
            .lock()
            .expect("account display name cache lock poisoned")
    }
}

impl std::fmt::Debug for AccountDisplayNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountDisplayNames")
            .field("cached", &self.lock().len())
            .finish()
    }
}

/// The name as stamped: surrounding whitespace removed, and none at all for
/// a blank one, which clients then show by localpart.
pub fn normalize_display_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::actor::DbExecute;
    use crate::db::DatabasePool;
    use std::sync::Arc;

    async fn pool() -> Arc<DatabasePool> {
        crate::server::routes::websocket::tests::create_test_websocket_state()
            .await
            .deps
            .app_state
            .db_pool
            .clone()
    }

    async fn insert_user(pool: &DatabasePool, jid: &str, display_name: Option<&str>) {
        let localpart = jid.split('@').next().expect("localpart");
        pool.global_actor()
            .ask(DbExecute {
                sql: "INSERT INTO users \
                      (jid, username, xmpp_localpart, localpart_key, display_name, avatar_url, \
                       primary_email, created_at, updated_at) \
                      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                    .to_string(),
                params: vec![
                    jid.into(),
                    localpart.into(),
                    localpart.into(),
                    localpart.into(),
                    display_name.map_or(Value::NullText, Value::from),
                    Value::NullText,
                    Value::NullText,
                    "2026-01-01T00:00:00Z".into(),
                    "2026-01-01T00:00:00Z".into(),
                ],
            })
            .await
            .expect("insert user");
    }

    async fn set_name(pool: &DatabasePool, jid: &str, display_name: &str) {
        pool.global_actor()
            .ask(DbExecute {
                sql: "UPDATE users SET display_name = ? WHERE jid = ?".to_string(),
                params: vec![display_name.into(), jid.into()],
            })
            .await
            .expect("update user");
    }

    fn jid(raw: &str) -> BareJid {
        raw.parse().expect("bare jid")
    }

    #[test]
    fn blank_names_are_no_names() {
        assert_eq!(
            normalize_display_name("  Ada Lovelace "),
            Some("Ada Lovelace".into())
        );
        assert_eq!(normalize_display_name("   "), None);
        assert_eq!(normalize_display_name(""), None);
    }

    #[tokio::test]
    async fn resolves_local_accounts_and_caches_the_read() {
        let pool = pool().await;
        insert_user(&pool, "ada@example.com", Some(" Ada Lovelace ")).await;
        insert_user(&pool, "nameless@example.com", None).await;
        let names = AccountDisplayNames::new(pool.global_actor().clone());

        assert_eq!(
            names.resolve(&jid("ada@example.com")).await.as_deref(),
            Some("Ada Lovelace")
        );
        assert_eq!(names.resolve(&jid("nameless@example.com")).await, None);
        assert_eq!(names.resolve(&jid("remote@elsewhere.example")).await, None);

        // A changed row is not read again while the entry is fresh: stamping
        // costs no read per stanza.
        set_name(&pool, "ada@example.com", "Countess of Lovelace").await;
        assert_eq!(
            names.resolve(&jid("ada@example.com")).await.as_deref(),
            Some("Ada Lovelace")
        );

        // A sign-in records the new name; forgetting forces a read.
        names.record(&jid("ada@example.com"), Some("Augusta Ada King"));
        assert_eq!(
            names.resolve(&jid("ada@example.com")).await.as_deref(),
            Some("Augusta Ada King")
        );
        names.forget(&jid("ada@example.com"));
        assert_eq!(
            names.resolve(&jid("ada@example.com")).await.as_deref(),
            Some("Countess of Lovelace")
        );
    }

    #[tokio::test]
    async fn resolve_many_returns_only_named_accounts() {
        let pool = pool().await;
        insert_user(&pool, "ada@example.com", Some("Ada Lovelace")).await;
        insert_user(&pool, "grace@example.com", Some("Grace Hopper")).await;
        insert_user(&pool, "nameless@example.com", None).await;
        let names = AccountDisplayNames::new(pool.global_actor().clone());
        // One cached, the rest read in one go.
        assert!(names.resolve(&jid("ada@example.com")).await.is_some());

        let accounts = [
            jid("ada@example.com"),
            jid("grace@example.com"),
            jid("nameless@example.com"),
            jid("remote@elsewhere.example"),
            jid("grace@example.com"),
        ];
        let resolved = names.resolve_many(&accounts).await;

        assert_eq!(resolved.len(), 2, "{resolved:?}");
        assert_eq!(
            resolved.get(&jid("ada@example.com")).map(String::as_str),
            Some("Ada Lovelace")
        );
        assert_eq!(
            resolved.get(&jid("grace@example.com")).map(String::as_str),
            Some("Grace Hopper")
        );
    }
}
