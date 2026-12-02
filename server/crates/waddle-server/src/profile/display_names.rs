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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jid::BareJid;
use lru::LruCache;
use tracing::warn;

use crate::db::actor::DbQuery;
use crate::db::{row_value, DatabasePool, Value, ValueExt};

/// Accounts whose names stay cached. A miss costs one read.
const CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(16_384).expect("non-zero capacity");

/// How long a name read from the database is used before it is read again.
/// It bounds how long another node keeps showing a name changed by a
/// sign-in it did not handle.
const ENTRY_TTL: Duration = Duration::from_secs(300);

/// Accounts read per query when a room replays many occupants at once.
const LOOKUP_CHUNK: usize = 256;

#[derive(Clone)]
struct CachedName {
    name: Option<String>,
    read_at: Instant,
}

/// Process-wide cache of local accounts' display names, keyed by bare JID.
/// A read goes to the database of the tenant the account is at, which the
/// caller names; the JID carries the tenant, so one cache serves them all.
///
/// An account without a `users` row (a native account, a remote JID, a
/// room) caches as having no name, so it costs one read per
/// [`ENTRY_TTL`] like any other.
pub struct AccountDisplayNames {
    entries: Mutex<LruCache<BareJid, CachedName>>,
}

impl AccountDisplayNames {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(LruCache::new(CACHE_CAPACITY)),
        }
    }

    /// The display name of `account`, if it has one.
    pub async fn resolve(&self, db: &DatabasePool, account: &BareJid) -> Option<String> {
        if let Some(cached) = self.cached(account) {
            return cached;
        }
        self.read_and_cache(db, std::slice::from_ref(account))
            .await
            .remove(account)
            .flatten()
    }

    /// The display names of those `accounts` that have one, with at most one
    /// read per [`LOOKUP_CHUNK`] uncached accounts.
    ///
    /// `db_of` names the database of the tenant an account is at; accounts
    /// of tenants sharing a database are read together.
    pub async fn resolve_many<'a>(
        &self,
        accounts: impl IntoIterator<Item = &'a BareJid>,
        db_of: impl Fn(&BareJid) -> Arc<DatabasePool>,
    ) -> HashMap<BareJid, String> {
        let mut names = HashMap::new();
        let mut seen = HashSet::new();
        let mut missing: Vec<(Arc<DatabasePool>, Vec<BareJid>)> = Vec::new();
        for account in accounts {
            if !seen.insert(account) {
                continue;
            }
            match self.cached(account) {
                Some(Some(name)) => {
                    names.insert(account.clone(), name);
                }
                Some(None) => {}
                None => {
                    let db = db_of(account);
                    match missing
                        .iter_mut()
                        .find(|(known, _)| Arc::ptr_eq(known, &db))
                    {
                        Some((_, group)) => group.push(account.clone()),
                        None => missing.push((db, vec![account.clone()])),
                    }
                }
            }
        }
        for (db, group) in &missing {
            for chunk in group.chunks(LOOKUP_CHUNK) {
                names.extend(
                    self.read_and_cache(db, chunk)
                        .await
                        .into_iter()
                        .filter_map(|(account, name)| Some((account, name?))),
                );
            }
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
    async fn read_and_cache(
        &self,
        db: &DatabasePool,
        accounts: &[BareJid],
    ) -> HashMap<BareJid, Option<String>> {
        let Some(rows) = self.read(db, accounts).await else {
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

    async fn read(
        &self,
        db: &DatabasePool,
        accounts: &[BareJid],
    ) -> Option<Vec<(BareJid, Option<String>)>> {
        if accounts.is_empty() {
            return Some(Vec::new());
        }
        let placeholders = vec!["?"; accounts.len()].join(", ");
        let rows = db
            .global_actor()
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

    fn lock(&self) -> std::sync::MutexGuard<'_, LruCache<BareJid, CachedName>> {
        self.entries
            .lock()
            .expect("account display name cache lock poisoned")
    }
}

impl Default for AccountDisplayNames {
    fn default() -> Self {
        Self::new()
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
        let names = AccountDisplayNames::new();

        assert_eq!(
            names
                .resolve(&pool, &jid("ada@example.com"))
                .await
                .as_deref(),
            Some("Ada Lovelace")
        );
        assert_eq!(
            names.resolve(&pool, &jid("nameless@example.com")).await,
            None
        );
        assert_eq!(
            names.resolve(&pool, &jid("remote@elsewhere.example")).await,
            None
        );

        // A changed row is not read again while the entry is fresh: stamping
        // costs no read per stanza.
        set_name(&pool, "ada@example.com", "Countess of Lovelace").await;
        assert_eq!(
            names
                .resolve(&pool, &jid("ada@example.com"))
                .await
                .as_deref(),
            Some("Ada Lovelace")
        );

        // A sign-in records the new name; forgetting forces a read.
        names.record(&jid("ada@example.com"), Some("Augusta Ada King"));
        assert_eq!(
            names
                .resolve(&pool, &jid("ada@example.com"))
                .await
                .as_deref(),
            Some("Augusta Ada King")
        );
        names.forget(&jid("ada@example.com"));
        assert_eq!(
            names
                .resolve(&pool, &jid("ada@example.com"))
                .await
                .as_deref(),
            Some("Countess of Lovelace")
        );
    }

    #[tokio::test]
    async fn resolve_many_returns_only_named_accounts() {
        let pool = pool().await;
        insert_user(&pool, "ada@example.com", Some("Ada Lovelace")).await;
        insert_user(&pool, "grace@example.com", Some("Grace Hopper")).await;
        insert_user(&pool, "nameless@example.com", None).await;
        let names = AccountDisplayNames::new();
        // One cached, the rest read in one go.
        assert!(names
            .resolve(&pool, &jid("ada@example.com"))
            .await
            .is_some());

        let accounts = [
            jid("ada@example.com"),
            jid("grace@example.com"),
            jid("nameless@example.com"),
            jid("remote@elsewhere.example"),
            jid("grace@example.com"),
        ];
        let resolved = names.resolve_many(&accounts, |_| Arc::clone(&pool)).await;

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
