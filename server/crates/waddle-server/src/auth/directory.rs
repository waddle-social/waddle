//! Unified local-account existence across Waddle's two registration paths.
//!
//! Waddle stores local identities in two tables that are populated by
//! independent provisioning flows:
//!
//! - `users` — accounts created through OIDC/web login and the account rows
//!   session creation writes, keyed by `(tenant_id, localpart_key)`. These
//!   carry no password material and no `domain` column: `tenant_id` is the
//!   account's domain, which names its tenant.
//! - `native_users` — XEP-0077 / SCRAM accounts, keyed by
//!   `(username, domain)` and by their bare JID (`jid_key`).
//!
//! One server hosts several tenants in one database, so every lookup names
//! the account's tenant: an account at one domain is never found under the
//! same localpart at another. A JID belongs to a real local account when it
//! is present in *either* table. Callers that must recognise every
//! registered identity — regardless of how it was provisioned — use
//! [`local_account_exists`] rather than
//! [`crate::auth::NativeUserStore::user_exists`], which only sees native
//! accounts and therefore reports every OIDC user as non-existent.
//!
//! The admin Users panel already unions both tables for the same reason (see
//! `admin/users_list.rs`); this is the single-row existence counterpart.

use crate::db::actor::RowValues;
use crate::db::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;

use kameo::actor::ActorRef;
use tracing::warn;
use waddle_xmpp::identity::{parse_bare_jid, CanonicalBareJid, CanonicalDomain};

use crate::db::actor::{DbActor, DbExecute, DbQuery, DbQueryOne, GetDatabase};
use crate::db::{row_value, DatabaseDriver, ValueExt};

use super::AuthError;

#[cfg(test)]
mod tests;

/// The lookup key of an account name: its localpart as the JID library
/// prepares it (Nodeprep). `None` when the name is no valid localpart.
///
/// Keys index the account stores and detect names that fold together, so a
/// legacy native `Bob` keeps the key `bob` and blocks registering `bob`.
/// They never resolve an input: lookups take the input exactly
/// ([`exact_account_jid`]) and refuse a spelling preparation would change.
pub(crate) fn canonical_localpart(name: &str) -> Option<jid::NodePart> {
    jid::NodePart::new(name).ok().map(Cow::into_owned)
}

/// The lookup key of the account `name@domain`: [`canonical_localpart`] at
/// the domain's canonical form. See [`canonical_localpart`] for its use.
pub(crate) use waddle_db::retirement::canonical_account_jid;

/// The account address an input names under the identity profile: `name`
/// exactly as given at the canonical `domain`. `None` when preparation would
/// change either part, so a spelling such as `Alice` or `straße` is never
/// folded onto the account keyed `alice` or `strasse`.
pub(crate) fn exact_account_jid(name: &str, domain: &str) -> Option<CanonicalBareJid> {
    let domain = CanonicalDomain::parse_exact(domain).ok()?;
    CanonicalBareJid::from_parts(name, &domain).ok()
}

/// Startup pass before the node serves: move every account row written in
/// the legacy `'default'` tenant to the tenant of its domain
/// ([`backfill_account_tenants`]), give every account row written without
/// one its canonical lookup key, make account keys unique per tenant
/// ([`ensure_tenant_localpart_key_unique`]), then drop roster items whose
/// contact is not an account on the owner's domain (rooms, extension bots,
/// names nobody registered) by the same rule the roster set and subscription
/// guards apply. `hosted` names the domains of each tenant this process
/// hosts: a contact that is an account of any of them stays while that
/// account exists, whichever tenant the owner is of. A contact at any other
/// domain is a remote contact, which the roster keeps whether S2S is enabled
/// or not (ADR-0020 D7, gate G18): while S2S is off it is unreachable, and
/// it is reachable again once S2S is enabled. Idempotent.
pub(crate) async fn reconcile_local_accounts(
    actor: &ActorRef<DbActor>,
    hosted: &[crate::destination::ServedDomains],
) -> Result<(), AuthError> {
    backfill_account_tenants(actor).await?;
    // Nodes starting together can race to key case-variant twins; the
    // loser's UPDATE trips the unique key index. A second pass sees the
    // winner's key and leaves the twin unkeyed, as a lone node would.
    if let Err(error) = backfill_account_keys(actor).await {
        warn!(%error, "account key backfill failed; retrying once");
        backfill_account_keys(actor).await?;
    }
    ensure_tenant_localpart_key_unique(actor).await?;
    prune_roster_contacts(actor, hosted).await
}

/// How often a serving node keys account rows written without one and
/// moves rows written in the legacy tenant to their own. During a rolling
/// upgrade, nodes predating the keys or the tenant column still write such
/// rows, which lookups miss until then.
pub(crate) const ACCOUNT_KEY_BACKFILL_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(300);

/// Keys account rows written without one, and moves rows written in the
/// legacy tenant to their own, every `every`, after the startup pass, on
/// every served tenant's account database (ADR-0022), including a tenant
/// opened after startup. When every row has its key and tenant that is four
/// indexed reads and a read of `native_users` per database, which has no
/// index leading with `tenant_id`. Stops once the state is dropped.
pub(crate) fn spawn_account_key_backfill(
    state: &std::sync::Arc<crate::server::AppState>,
    every: std::time::Duration,
) {
    let state = std::sync::Arc::downgrade(state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        // The startup pass has just run.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = state.upgrade() else {
                break;
            };
            for (tenant_id, db) in state.served_account_dbs() {
                let actor = db.global_actor();
                if let Err(error) = backfill_account_tenants(actor).await {
                    warn!(%tenant_id, %error, "account tenant backfill failed; will retry next tick");
                }
                if let Err(error) = backfill_account_keys(actor).await {
                    warn!(%tenant_id, %error, "account key backfill failed; will retry next tick");
                }
            }
        }
    });
}

/// Whether `contact` is at a domain no tenant of `hosted` serves and that a
/// federation route could reach.
fn is_remote_contact(hosted: &[crate::destination::ServedDomains], contact: &jid::BareJid) -> bool {
    let Some(first) = hosted.first() else {
        return false;
    };
    !hosted.iter().any(|served| served.serves(contact.domain()))
        && matches!(
            first.classify(Some(&jid::Jid::from(contact.clone()))),
            crate::destination::Destination::Remote(_)
        )
}

/// Each pruned owner also loses its XEP-0237 version, so a cached roster no
/// longer matches and is refetched.
// ponytail: reads every roster row each startup; page by owner if rosters grow large.
async fn prune_roster_contacts(
    actor: &ActorRef<DbActor>,
    hosted: &[crate::destination::ServedDomains],
) -> Result<(), AuthError> {
    let items = query(
        actor,
        "SELECT user_jid, contact_jid FROM roster_items",
        vec![],
    )
    .await?;
    let mut accounts = HashMap::new();
    for row in items {
        let owner = text(&row, 0)?;
        let contact = text(&row, 1)?;
        let keep = match (
            owner.parse::<jid::BareJid>(),
            contact.parse::<jid::BareJid>(),
        ) {
            (Ok(_), Ok(contact)) if is_remote_contact(hosted, &contact) => true,
            // A contact at an account domain this process hosts is an
            // account of that tenant: it stays while the account exists.
            (Ok(_), Ok(contact))
                if hosted
                    .iter()
                    .any(|served| *served.local() == *contact.domain()) =>
            {
                match accounts.get(&contact) {
                    Some(exists) => *exists,
                    None => {
                        let exists =
                            local_account_jid_exists(actor, &contact, contact.domain().as_str())
                                .await?;
                        accounts.insert(contact, exists);
                        exists
                    }
                }
            }
            _ => false,
        };
        if keep {
            continue;
        }
        // The version goes first: a failure between the two leaves an item
        // the next pass prunes, never an item gone under a version that
        // still matches the client's cached roster.
        execute(
            actor,
            "DELETE FROM roster_versions WHERE user_jid = ?",
            vec![owner.as_str().into()],
        )
        .await?;
        execute(
            actor,
            "DELETE FROM roster_items WHERE user_jid = ? AND contact_jid = ?",
            vec![owner.into(), contact.into()],
        )
        .await?;
    }
    Ok(())
}

// ponytail: one UPDATE per unkeyed row; batch it if a large legacy table makes startup slow.
async fn backfill_account_keys(actor: &ActorRef<DbActor>) -> Result<(), AuthError> {
    let native = query(
        actor,
        "SELECT username, domain FROM native_users WHERE jid_key IS NULL ORDER BY id",
        vec![],
    )
    .await?;
    for row in native {
        let username = text(&row, 0)?;
        let domain = text(&row, 1)?;
        let Some(jid) = canonical_account_jid(&username, &domain) else {
            warn!(%username, %domain, "native account name is no JID; it gets no lookup key");
            continue;
        };
        // Registration compared raw names, so differently cased names may
        // share a JID: the oldest account keeps it.
        let keyed = execute(
            actor,
            "UPDATE native_users SET jid_key = ? \
             WHERE username = ? AND domain = ? AND jid_key IS NULL \
             AND NOT EXISTS (SELECT 1 FROM native_users WHERE jid_key = ?)",
            vec![
                jid.as_str().into(),
                username.as_str().into(),
                domain.as_str().into(),
                jid.as_str().into(),
            ],
        )
        .await?;
        if keyed == 0 {
            warn!(%username, %jid, "native account shares its JID with an older account; it gets no lookup key");
        }
    }

    let users = query(
        actor,
        "SELECT jid, xmpp_localpart FROM users WHERE localpart_key IS NULL",
        vec![],
    )
    .await?;
    for row in users {
        let user_jid = text(&row, 0)?;
        let localpart = text(&row, 1)?;
        let Some(key) = canonical_localpart(&localpart) else {
            warn!(%user_jid, "account localpart is no JID localpart; it gets no lookup key");
            continue;
        };
        // A key is unique within its tenant: a case-variant twin of an
        // account keyed there stays unkeyed, as a native twin does.
        let keyed = execute(
            actor,
            "UPDATE users SET localpart_key = ? \
             WHERE jid = ? AND localpart_key IS NULL \
             AND NOT EXISTS (SELECT 1 FROM users AS keyed \
                 WHERE keyed.tenant_id = users.tenant_id AND keyed.localpart_key = ?)",
            vec![
                key.as_str().into(),
                user_jid.as_str().into(),
                key.as_str().into(),
            ],
        )
        .await?;
        if keyed == 0 {
            warn!(%user_jid, "account shares its lookup key with another account of its tenant; it gets no lookup key");
        }
    }
    Ok(())
}

/// The tenant every account row was written in before rows named their own:
/// the column's default, which session creation used to leave in place.
const LEGACY_TENANT_ID: &str = "default";

/// The tenant of the account `jid`: its domain, in canonical form. `None`
/// when the stored text is no bare JID.
pub(crate) fn tenant_of_account(jid: &str) -> Option<CanonicalDomain> {
    let jid = jid.parse::<jid::BareJid>().ok()?;
    CanonicalDomain::from_domain(jid.domain()).ok()
}

/// Move every account row written in the legacy tenant ([`LEGACY_TENANT_ID`])
/// to the tenant of its domain: account rows and identity-provider links by
/// the domain of their account's JID, native rows by their own domain.
/// Lookups read only an account's own tenant, so a row left in the legacy
/// tenant is no account to them. Idempotent: each pass changes only rows
/// still in the legacy tenant.
///
/// A row whose JID or domain has no canonical form, or whose move would
/// collide with another row of its tenant, stays where it is and is logged;
/// the other rows move.
pub(crate) async fn backfill_account_tenants(actor: &ActorRef<DbActor>) -> Result<(), AuthError> {
    let users = query(
        actor,
        "SELECT jid FROM users WHERE tenant_id = ?",
        vec![LEGACY_TENANT_ID.into()],
    )
    .await?;
    for row in users {
        let user_jid = text(&row, 0)?;
        let Some(tenant) = tenant_of_account(&user_jid) else {
            warn!(%user_jid, "account JID has no canonical domain; it stays in the legacy tenant");
            continue;
        };
        move_to_tenant(
            actor,
            "UPDATE users SET tenant_id = ? WHERE jid = ? AND tenant_id = ?",
            tenant.as_str(),
            user_jid.as_str().into(),
        )
        .await;
    }

    let identities = query(
        actor,
        "SELECT id, user_jid FROM auth_identities WHERE tenant_id = ?",
        vec![LEGACY_TENANT_ID.into()],
    )
    .await?;
    for row in identities {
        let id = text(&row, 0)?;
        let user_jid = text(&row, 1)?;
        let Some(tenant) = tenant_of_account(&user_jid) else {
            warn!(%user_jid, "identity link's account JID has no canonical domain; it stays in the legacy tenant");
            continue;
        };
        move_to_tenant(
            actor,
            "UPDATE auth_identities SET tenant_id = ? WHERE id = ? AND tenant_id = ?",
            tenant.as_str(),
            id.into(),
        )
        .await;
    }

    let native = query(
        actor,
        "SELECT id, username, domain FROM native_users WHERE tenant_id = ?",
        vec![LEGACY_TENANT_ID.into()],
    )
    .await?;
    for row in native {
        let id = row_value(&row, 0)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?
            .clone();
        let username = text(&row, 1)?;
        let domain = text(&row, 2)?;
        let Ok(tenant) = CanonicalDomain::prepare(&domain) else {
            warn!(%username, %domain, "native account domain has no canonical form; it stays in the legacy tenant");
            continue;
        };
        move_to_tenant(
            actor,
            "UPDATE native_users SET tenant_id = ? WHERE id = ? AND tenant_id = ?",
            tenant.as_str(),
            id,
        )
        .await;
    }
    Ok(())
}

/// Run one row's move out of the legacy tenant: `sql` sets `tenant_id` to
/// its first parameter where the row named by the second is still in the
/// legacy tenant. A failure leaves that row in place for the next pass and
/// the other rows still move.
async fn move_to_tenant(actor: &ActorRef<DbActor>, sql: &str, tenant: &str, row: Value) {
    if let Err(error) = execute(
        actor,
        sql,
        vec![tenant.into(), row, LEGACY_TENANT_ID.into()],
    )
    .await
    {
        warn!(%error, %tenant, "account row could not move to its tenant; it stays in the legacy tenant");
    }
}

/// Name of the index that makes an account's lookup key unique within its
/// tenant.
const TENANT_LOCALPART_KEY_INDEX: &str = "idx_users_tenant_localpart_key";

/// Make `users (tenant_id, localpart_key)` unique, so no two account rows of
/// a tenant answer to one lookup key, on SQLite, the engine that holds the
/// control database. The v1 schema files are checksummed against the
/// migration ledger and stay as they are, so the index is created here,
/// after the tenant and key backfills, like the other runtime-created
/// indexes. Idempotent.
///
/// Rows an earlier key backfill keyed as case-variant twins in one tenant
/// would make the index fail: every twin but one first loses its key, so it
/// is no account to lookups, as an unkeyed native twin is. The row whose
/// stored localpart is its key keeps it, else the oldest row.
///
/// On PostgreSQL the runtime role may not create indexes on the account
/// tables; there the key backfill's twin guard keeps keys unique and the
/// index waits for a catalog migration.
async fn ensure_tenant_localpart_key_unique(actor: &ActorRef<DbActor>) -> Result<(), AuthError> {
    let database = actor
        .ask(GetDatabase)
        .await
        .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
    if database.driver() != DatabaseDriver::Sqlite {
        return Ok(());
    }
    let twins = query(
        actor,
        "SELECT tenant_id, localpart_key FROM users WHERE localpart_key IS NOT NULL \
         GROUP BY tenant_id, localpart_key HAVING COUNT(*) > 1",
        vec![],
    )
    .await?;
    for row in twins {
        let tenant = text(&row, 0)?;
        let key = text(&row, 1)?;
        let holders = query(
            actor,
            "SELECT jid FROM users WHERE tenant_id = ? AND localpart_key = ? \
             ORDER BY CASE WHEN xmpp_localpart = localpart_key THEN 0 ELSE 1 END, created_at, jid",
            vec![tenant.as_str().into(), key.as_str().into()],
        )
        .await?;
        for holder in holders.iter().skip(1) {
            let user_jid = text(holder, 0)?;
            warn!(%user_jid, %tenant, "account shares its lookup key with another account of its tenant; it loses its lookup key");
            execute(
                actor,
                "UPDATE users SET localpart_key = NULL WHERE jid = ?",
                vec![user_jid.into()],
            )
            .await?;
        }
    }
    execute(
        actor,
        &format!(
            "CREATE UNIQUE INDEX IF NOT EXISTS {TENANT_LOCALPART_KEY_INDEX} \
             ON users (tenant_id, localpart_key)"
        ),
        vec![],
    )
    .await?;
    Ok(())
}

async fn query(
    actor: &ActorRef<DbActor>,
    sql: &str,
    params: Vec<Value>,
) -> Result<Vec<RowValues>, AuthError> {
    actor
        .ask(DbQuery {
            sql: sql.to_string(),
            params,
        })
        .await
        .map_err(|error| AuthError::DatabaseError(error.to_string()))
}

async fn execute(
    actor: &ActorRef<DbActor>,
    sql: &str,
    params: Vec<Value>,
) -> Result<u64, AuthError> {
    actor
        .ask(DbExecute {
            sql: sql.to_string(),
            params,
        })
        .await
        .map_err(|error| AuthError::DatabaseError(error.to_string()))
}

fn text(row: &[Value], index: usize) -> Result<String, AuthError> {
    row_value(row, index)
        .and_then(ValueExt::as_string)
        .map_err(|error| AuthError::DatabaseError(error.to_string()))
}

/// Exact matches on the indexed keys: (tenant, canonical localpart) for
/// account rows, canonical JID for native rows.
const ACCOUNT_EXISTS_SQL: &str = "SELECT 1 FROM users WHERE tenant_id = ? AND localpart_key = ? \
     UNION ALL \
     SELECT 1 FROM native_users WHERE jid_key = ? \
     LIMIT 1";

/// The keys an existence check of one account compares with the stored
/// lookup keys. Every check of whether an account exists reads these keys
/// and nothing else, so that a read outside a transaction and one inside it
/// agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountLookupKeys {
    /// `users.tenant_id`: the account's canonical domain, which names its
    /// tenant. Account rows carry no domain column, so the tenant is what
    /// keeps `alice` at one domain from answering for `alice` at another.
    pub(crate) tenant: String,
    /// `users.localpart_key`.
    pub(crate) localpart: String,
    /// `native_users.jid_key`: the canonical bare JID.
    pub(crate) jid: String,
}

impl AccountLookupKeys {
    fn of(jid: &CanonicalBareJid) -> Option<Self> {
        Some(Self {
            tenant: jid.domain().as_str().to_owned(),
            localpart: jid.localpart()?.as_str().to_owned(),
            jid: jid.as_str().to_owned(),
        })
    }

    fn exists_params(&self) -> Vec<Value> {
        vec![
            self.tenant.as_str().into(),
            self.localpart.as_str().into(),
            self.jid.as_str().into(),
        ]
    }
}

async fn account_exists(
    actor: &ActorRef<DbActor>,
    keys: &AccountLookupKeys,
) -> Result<bool, AuthError> {
    let row = actor
        .ask(DbQueryOne {
            sql: ACCOUNT_EXISTS_SQL.to_string(),
            params: keys.exists_params(),
        })
        .await
        .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
    Ok(row.is_some())
}

/// Returns `true` when `localpart@domain` resolves to a registered local
/// account through either the OIDC `users` table or the native `native_users`
/// table.
///
/// The input is taken exactly under the identity profile: a localpart that
/// preparation would change (`Alice`, `straße`) names no account. It is then
/// compared with the stored lookup keys, so an account registered before the
/// profile is found under the spelling its key records. `users` rows carry
/// no `domain` column, so they are matched on the localpart within the
/// tenant `domain` names; native accounts on their bare JID. An account of
/// another tenant with the same localpart is never found.
pub async fn local_account_exists(
    actor: &ActorRef<DbActor>,
    localpart: &str,
    domain: &str,
) -> Result<bool, AuthError> {
    let Some(keys) = exact_account_jid(localpart, domain)
        .as_ref()
        .and_then(AccountLookupKeys::of)
    else {
        return Ok(false);
    };
    account_exists(actor, &keys).await
}

/// The keys an existence check of the account `jid` names at
/// `local_domain` compares with the stored lookup keys (see
/// [`AccountLookupKeys`]). `None` when `jid` is at another domain, has no
/// localpart, or names a localpart preparation would change: such a JID
/// names no account.
///
/// A row written without a lookup key is no account to them; the startup
/// pass keys every row but a case-variant twin of a keyed one, which
/// retirement removes with the account it folds onto.
pub(crate) fn account_lookup_keys(
    jid: &jid::BareJid,
    local_domain: &str,
) -> Option<AccountLookupKeys> {
    let node = jid.node()?;
    if jid.domain().as_str() != local_domain {
        return None;
    }
    AccountLookupKeys::of(&exact_account_jid(node.as_str(), local_domain)?)
}

/// Returns `true` when `jid` is a registered account on `local_domain`,
/// under [`account_lookup_keys`]. A JID on any other domain (a room, an
/// extension bot, a remote account) or one without a localpart is never an
/// account.
pub async fn local_account_jid_exists(
    actor: &ActorRef<DbActor>,
    jid: &jid::BareJid,
    local_domain: &str,
) -> Result<bool, AuthError> {
    let Some(keys) = account_lookup_keys(jid, local_domain) else {
        return Ok(false);
    };
    account_exists(actor, &keys).await
}

/// XEP-0055 directory entries from both account stores, for the accounts
/// of the tenant `domain` names only. Prefer OIDC profile data for a shared
/// JID, and rank exact identities before the result limit.
///
/// A query is free text matched case-insensitively against names. A query
/// that is a canonical account address at `domain` matches by its localpart;
/// one that is not canonical stays free text and is never folded into an
/// address. An entry is returned only under its stored name's canonical
/// address; a row whose stored name preparation would change is left out
/// rather than presented under another account's address.
///
/// Rows are one account only when their stored names are identical (an OIDC
/// row and a native row for the same name). Names that differ only
/// in case are different rows, so a legacy `Bob` never takes the place of
/// the canonical `bob` before the non-canonical row is left out.
pub(crate) async fn search_local_accounts(
    actor: &ActorRef<DbActor>,
    domain: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<waddle_xmpp::UserDirectoryEntry>, AuthError> {
    let query = query.trim();
    let address = parse_bare_jid(query)
        .ok()
        .filter(|address| address.domain().as_str() == domain);
    let query = address
        .as_ref()
        .and_then(|address| address.node())
        .map_or(query, |node| node.as_str())
        .to_lowercase();
    let pattern = format!("%{}%", escape_like_pattern(&query));
    let rows = actor
        .ask(DbQuery {
            sql: r#"
                WITH accounts AS (
                    SELECT username, xmpp_localpart, display_name, avatar_url, 0 AS source
                    FROM users WHERE tenant_id = ?
                    UNION ALL
                    SELECT username, username, NULL, NULL, 1
                    FROM native_users WHERE domain = ?
                ), ranked AS (
                    SELECT *, ROW_NUMBER() OVER (
                        PARTITION BY xmpp_localpart ORDER BY source, username
                    ) AS position
                    FROM accounts
                )
                SELECT username, xmpp_localpart, display_name, avatar_url
                FROM ranked
                WHERE position = 1 AND (
                    LOWER(username) LIKE ? ESCAPE '\'
                    OR LOWER(xmpp_localpart) LIKE ? ESCAPE '\'
                    OR LOWER(display_name) LIKE ? ESCAPE '\'
                )
                ORDER BY CASE
                    WHEN LOWER(xmpp_localpart) = ? THEN 0
                    WHEN LOWER(username) = ? THEN 1
                    ELSE 2
                END, username, xmpp_localpart
                LIMIT ?
            "#
            .to_string(),
            params: vec![
                domain.into(),
                domain.into(),
                pattern.as_str().into(),
                pattern.as_str().into(),
                pattern.as_str().into(),
                query.as_str().into(),
                query.as_str().into(),
                i64::try_from(limit).unwrap_or(i64::MAX).into(),
            ],
        })
        .await
        .map_err(|error| AuthError::DatabaseError(error.to_string()))?;

    let mut entries = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    for row in rows {
        let username = row_value(&row, 0)
            .and_then(ValueExt::as_string)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
        let localpart = row_value(&row, 1)
            .and_then(ValueExt::as_string)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
        // Build the address from the stored localpart exactly; username slug
        // generation would change valid native names such as `alice+work`
        // into another account, and preparation would fold a legacy name
        // such as `Bob` onto the account keyed `bob`.
        let Some(jid) = exact_account_jid(&localpart, domain).map(CanonicalBareJid::into_bare_jid)
        else {
            continue;
        };
        if !seen.insert(jid.clone()) {
            continue;
        }
        let display_name = row_value(&row, 2)
            .and_then(ValueExt::as_optional_string)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
        let avatar_url = row_value(&row, 3)
            .and_then(ValueExt::as_optional_string)
            .map_err(|error| AuthError::DatabaseError(error.to_string()))?;
        entries.push(waddle_xmpp::UserDirectoryEntry {
            jid,
            username,
            display_name,
            avatar_url,
        });
    }
    Ok(entries)
}

fn escape_like_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}
