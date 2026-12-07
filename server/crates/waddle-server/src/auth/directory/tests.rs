use super::{
    account_lookup_keys, canonical_localpart, local_account_exists, local_account_jid_exists,
    reconcile_local_accounts, search_local_accounts,
};
use crate::auth::{NativeUserStore, RegisterRequest};
use crate::db::actor::{DbActor, DbExecute, DbQuery};
use crate::db::{Database, Value};
use kameo::actor::{ActorRef, Spawn};
use std::sync::Arc;

async fn test_actor() -> ActorRef<DbActor> {
    let db = Database::in_memory("test-local-directory")
        .await
        .expect("create test database");
    let db = Arc::new(db);
    DbActor::spawn(DbActor::new((*db).clone()))
}

/// Insert an OIDC-provisioned identity directly into the `users` table, the
/// way the OIDC login flow does (see `auth/identity.rs::create_user`).
async fn seed_oidc_user(actor: &ActorRef<DbActor>, localpart: &str) {
    actor
        .ask(DbExecute {
            sql: "INSERT INTO users \
                  (jid, username, xmpp_localpart, localpart_key, display_name, avatar_url, primary_email, tenant_id, created_at, updated_at) \
                  VALUES (?, ?, ?, ?, ?, ?, ?, 'localhost', ?, ?)"
                .to_string(),
            params: vec![
                format!("{localpart}@localhost").into(),
                localpart.into(),
                localpart.into(),
                localpart.into(),
                "Test User".into(),
                crate::db::Value::NullText,
                crate::db::Value::NullText,
                "2026-01-01T00:00:00Z".into(),
                "2026-01-01T00:00:00Z".into(),
            ],
        })
        .await
        .expect("seed oidc user");
}

/// An OIDC user lives only in `users`, never in `native_users`. The unified
/// directory check must still recognise it — this is the exact regression
/// behind "group-DM member does not exist" for web-registered accounts.
#[tokio::test]
async fn finds_oidc_only_user() {
    let actor = test_actor().await;
    seed_oidc_user(&actor, "icepuma").await;

    // The native-only check is blind to OIDC accounts...
    let native_only = NativeUserStore::new(actor.clone())
        .user_exists("icepuma", "localhost")
        .await
        .expect("native lookup");
    assert!(!native_only, "OIDC user must be absent from native_users");

    // ...but the unified directory check sees it.
    let exists = local_account_exists(&actor, "icepuma", "localhost")
        .await
        .expect("directory lookup");
    assert!(exists, "OIDC user must be recognised as a local account");
}

#[tokio::test]
async fn finds_native_user() {
    let actor = test_actor().await;
    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: "rawkode".to_string(),
            domain: "localhost".to_string(),
            password: "rawkode-pass-1234".to_string(),
            email: None,
        })
        .await
        .expect("register native user");

    let exists = local_account_exists(&actor, "rawkode", "localhost")
        .await
        .expect("directory lookup");
    assert!(exists, "native user must be recognised as a local account");
}

#[tokio::test]
async fn false_for_unknown_account() {
    let actor = test_actor().await;
    let exists = local_account_exists(&actor, "nobody", "localhost")
        .await
        .expect("directory lookup");
    assert!(!exists, "unknown localpart must not resolve to an account");
}

/// Native accounts are keyed by `(username, domain)`; a matching localpart on
/// a different domain must not be treated as the same account.
#[tokio::test]
async fn native_match_is_domain_scoped() {
    let actor = test_actor().await;
    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: "frank".to_string(),
            domain: "example.com".to_string(),
            password: "frank-pass-1234".to_string(),
            email: None,
        })
        .await
        .expect("register native user");

    let other_domain = local_account_exists(&actor, "frank", "other.test")
        .await
        .expect("directory lookup");
    assert!(
        !other_domain,
        "native account must not match across domains"
    );
}

/// Lookups take the input exactly under the identity profile and compare it
/// with the stored keys: a spelling preparation would change (`Ada`,
/// `straße`) names no account, while an OIDC account written before the
/// profile as `straße` is found under the key `strasse` it was given.
#[tokio::test]
async fn lookups_take_inputs_exactly_and_match_stored_keys() {
    let actor = test_actor().await;
    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: "ada".to_string(),
            domain: "localhost".to_string(),
            password: format!("{:x}", rand::random::<u64>()),
            email: None,
        })
        .await
        .expect("register native user");
    actor
        .ask(DbExecute {
            sql: "INSERT INTO users \
                  (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
                  VALUES (?, ?, ?, ?, 'localhost', ?, ?)"
                .to_string(),
            params: vec![
                "straße@localhost".into(),
                "straße".into(),
                "straße".into(),
                canonical_localpart("straße")
                    .expect("valid localpart")
                    .as_str()
                    .into(),
                "2026-01-01T00:00:00Z".into(),
                "2026-01-01T00:00:00Z".into(),
            ],
        })
        .await
        .expect("seed oidc user");

    for name in ["ada", "strasse"] {
        assert!(
            local_account_exists(&actor, name, "localhost")
                .await
                .expect("directory lookup"),
            "{name} names an account"
        );
    }
    for name in ["Ada", "ADA", "STRASSE", "straße", "ada\u{ad}"] {
        assert!(
            !local_account_exists(&actor, name, "localhost")
                .await
                .expect("directory lookup"),
            "{name} is not folded onto an account"
        );
    }
    let jid: jid::BareJid = "ada@localhost".parse().expect("jid");
    assert!(local_account_jid_exists(&actor, &jid, "localhost")
        .await
        .expect("directory lookup"));
    assert!(!local_account_exists(&actor, "bob", "localhost")
        .await
        .expect("directory lookup"));
}

/// The existence lookup searches both key indexes instead of scanning a
/// table per check, which `lower(username)` forced: account rows by the
/// per-tenant key index the startup pass creates.
#[tokio::test]
async fn existence_lookup_searches_the_key_indexes() {
    let db = Database::in_memory("test-local-directory-plan")
        .await
        .expect("create test database");
    let actor = DbActor::spawn(DbActor::new(db.clone()));
    reconcile_local_accounts(&actor, &[])
        .await
        .expect("reconcile accounts");
    let conn = db.guard().await.expect("database guard");
    let mut rows = conn
        .query(
            &format!("EXPLAIN QUERY PLAN {}", super::ACCOUNT_EXISTS_SQL),
            crate::db_params!["localhost", "äda", "äda@localhost"],
        )
        .await
        .expect("query plan");
    let mut plan = Vec::new();
    while let Some(row) = rows.next().await.expect("plan row") {
        plan.push(row.get::<String>(3).expect("plan detail"));
    }
    let plan = plan.join("\n");
    assert!(plan.contains("idx_users_tenant_localpart_key"), "{plan}");
    assert!(plan.contains("idx_native_users_jid_key"), "{plan}");
    assert!(!plan.contains("SCAN"), "{plan}");
}

/// Rows a node predating the lookup keys writes while this one serves get
/// their keys from the periodic pass, without a restart.
#[tokio::test]
async fn periodic_backfill_keys_rows_written_without_keys() {
    let pool = crate::db::DatabasePool::try_new(crate::db::DatabaseConfig::default())
        .await
        .expect("database pool");
    let state = Arc::new(crate::server::AppState::new(Arc::new(pool)));
    let actor = state.db_pool.global_actor().clone();
    for sql in [
        "INSERT INTO native_users (username, domain, password_hash, salt, stored_key, server_key) \
         VALUES ('Bob', 'localhost', 'hash', 'salt', '', '')",
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) \
         VALUES ('straße@localhost', 'straße', 'straße', 'now', 'now')",
    ] {
        actor
            .ask(DbExecute {
                sql: sql.to_string(),
                params: vec![],
            })
            .await
            .expect("unkeyed account");
    }
    let found = |name: &'static str| {
        let actor = actor.clone();
        async move {
            local_account_exists(&actor, name, "localhost")
                .await
                .expect("directory lookup")
        }
    };
    assert!(!found("bob").await && !found("strasse").await);

    super::spawn_account_key_backfill(&state, std::time::Duration::from_millis(10));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !(found("bob").await && found("strasse").await) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the periodic pass keys both accounts");
}

/// An account row written by the identity-provider login of `localpart` at
/// `tenant`, keyed, in its own tenant.
async fn seed_tenant_user(
    actor: &ActorRef<DbActor>,
    localpart: &str,
    tenant: &str,
    display_name: &str,
) {
    actor
        .ask(DbExecute {
            sql: "INSERT INTO users \
                  (jid, username, xmpp_localpart, localpart_key, display_name, tenant_id, created_at, updated_at) \
                  VALUES (?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')"
                .to_string(),
            params: vec![
                format!("{localpart}@{tenant}").into(),
                localpart.into(),
                localpart.into(),
                localpart.into(),
                display_name.into(),
                tenant.into(),
            ],
        })
        .await
        .expect("seed tenant account");
}

async fn execute_sql(actor: &ActorRef<DbActor>, sql: &str) -> Result<u64, String> {
    actor
        .ask(DbExecute {
            sql: sql.to_string(),
            params: vec![],
        })
        .await
        .map_err(|error| error.to_string())
}

async fn single_text(actor: &ActorRef<DbActor>, sql: &str) -> Option<String> {
    let rows = actor
        .ask(DbQuery {
            sql: sql.to_string(),
            params: vec![],
        })
        .await
        .expect("query");
    rows.into_iter().next().and_then(|row| match row.first() {
        Some(Value::Text(text)) => Some(text.clone()),
        _ => None,
    })
}

/// One server hosts several tenants in one database. `alice` at `a.test`
/// is an account; `alice` at `b.test` is not, until `b.test` registers its
/// own, and then each tenant's existence check finds its own account only.
#[tokio::test]
async fn an_account_answers_only_for_its_own_tenant() {
    let actor = test_actor().await;
    seed_tenant_user(&actor, "alice", "a.test", "Alice A").await;

    assert!(local_account_exists(&actor, "alice", "a.test")
        .await
        .expect("lookup"));
    assert!(
        !local_account_exists(&actor, "alice", "b.test")
            .await
            .expect("lookup"),
        "alice@a.test must not make alice@b.test exist"
    );
    let other: jid::BareJid = "alice@b.test".parse().expect("jid");
    assert!(!local_account_jid_exists(&actor, &other, "b.test")
        .await
        .expect("lookup"));
    let keys = account_lookup_keys(&other, "b.test").expect("keys");
    assert_eq!(keys.tenant, "b.test");
    assert_eq!(keys.localpart, "alice");
    assert_eq!(keys.jid, "alice@b.test");

    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: "alice".to_string(),
            domain: "b.test".to_string(),
            password: format!("{:x}", rand::random::<u64>()),
            email: None,
        })
        .await
        .expect("alice registers at b.test as well");
    assert!(local_account_jid_exists(&actor, &other, "b.test")
        .await
        .expect("lookup"));
    assert_eq!(
        single_text(
            &actor,
            "SELECT tenant_id FROM native_users WHERE jid_key = 'alice@b.test'"
        )
        .await
        .as_deref(),
        Some("b.test"),
        "a native account is written in the tenant of its domain"
    );
    assert!(!local_account_exists(&actor, "alice", "c.test")
        .await
        .expect("lookup"));
}

/// XEP-0055 search lists the requesting tenant's accounts only: the other
/// tenant's `alice`, its profile data and its other accounts stay hidden.
#[tokio::test]
async fn directory_search_lists_only_the_requesting_tenant() {
    let actor = test_actor().await;
    seed_tenant_user(&actor, "alice", "a.test", "Alice A").await;
    seed_tenant_user(&actor, "alice", "b.test", "Alice B").await;
    seed_tenant_user(&actor, "bob", "b.test", "Bob B").await;
    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: "carol".to_string(),
            domain: "b.test".to_string(),
            password: format!("{:x}", rand::random::<u64>()),
            email: None,
        })
        .await
        .expect("register carol at b.test");

    let a = search_local_accounts(&actor, "a.test", "alice", 10)
        .await
        .expect("search a.test");
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].jid.as_str(), "alice@a.test");
    assert_eq!(a[0].display_name.as_deref(), Some("Alice A"));

    let b = search_local_accounts(&actor, "b.test", "alice", 10)
        .await
        .expect("search b.test");
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].jid.as_str(), "alice@b.test");
    assert_eq!(b[0].display_name.as_deref(), Some("Alice B"));

    for name in ["bob", "carol"] {
        assert!(search_local_accounts(&actor, "a.test", name, 10)
            .await
            .expect("search a.test")
            .is_empty());
        assert_eq!(
            search_local_accounts(&actor, "b.test", name, 10)
                .await
                .expect("search b.test")
                .len(),
            1
        );
    }
}

/// Rows written before accounts named their tenant sit in the `'default'`
/// tenant, where no lookup finds them. The startup pass moves each to the
/// tenant of its domain (account rows and identity links by their JID,
/// native rows by their domain), is idempotent, and then makes lookup keys
/// unique per tenant.
#[tokio::test]
async fn legacy_default_tenant_rows_move_to_the_tenant_of_their_domain() {
    let actor = test_actor().await;
    for sql in [
        "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, created_at, updated_at) \
         VALUES ('alice@a.test', 'alice', 'alice', 'alice', 'now', 'now')",
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) \
         VALUES ('bob@b.test', 'bob', 'bob', 'now', 'now')",
        "INSERT INTO native_users (username, domain, jid_key, password_hash, salt, stored_key, server_key) \
         VALUES ('carol', 'b.test', 'carol@b.test', 'hash', 'salt', '', '')",
        "INSERT INTO auth_identities (id, user_jid, provider_id, issuer, subject, raw_claims_json, created_at, last_login_at) \
         VALUES ('identity-1', 'alice@a.test', 'idp', 'https://idp.test', 'subject-1', '{}', 'now', 'now')",
    ] {
        execute_sql(&actor, sql).await.expect("legacy row");
    }
    assert!(
        !local_account_exists(&actor, "alice", "a.test")
            .await
            .expect("lookup"),
        "a row in the legacy tenant is no account to tenant lookups"
    );

    for _ in 0..2 {
        reconcile_local_accounts(&actor, &[])
            .await
            .expect("reconcile accounts");
        for (sql, tenant) in [
            (
                "SELECT tenant_id FROM users WHERE jid = 'alice@a.test'",
                "a.test",
            ),
            (
                "SELECT tenant_id FROM users WHERE jid = 'bob@b.test'",
                "b.test",
            ),
            (
                "SELECT tenant_id FROM native_users WHERE username = 'carol'",
                "b.test",
            ),
            (
                "SELECT tenant_id FROM auth_identities WHERE id = 'identity-1'",
                "a.test",
            ),
        ] {
            assert_eq!(
                single_text(&actor, sql).await.as_deref(),
                Some(tenant),
                "{sql}"
            );
        }
    }
    assert!(local_account_exists(&actor, "alice", "a.test")
        .await
        .expect("lookup"));
    assert!(local_account_exists(&actor, "bob", "b.test")
        .await
        .expect("bob is keyed and in his tenant"));
    assert!(!local_account_exists(&actor, "alice", "b.test")
        .await
        .expect("lookup"));
    assert!(!local_account_exists(&actor, "bob", "a.test")
        .await
        .expect("lookup"));

    assert_eq!(
        single_text(
            &actor,
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_users_tenant_localpart_key'"
        )
        .await
        .as_deref(),
        Some("idx_users_tenant_localpart_key")
    );
    // The same key in another tenant is another account; in the same
    // tenant it is refused.
    seed_tenant_user(&actor, "alice", "b.test", "Alice B").await;
    let twin = execute_sql(
        &actor,
        "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
         VALUES ('Alice@a.test', 'Alice', 'Alice', 'alice', 'a.test', 'now', 'now')",
    )
    .await;
    assert!(
        twin.is_err(),
        "a second key holder in a.test must be refused"
    );
}

/// Case-variant twins an earlier key backfill keyed in one tenant would
/// block the unique index: every twin but the canonical one loses its key.
/// The same key in another tenant is untouched.
#[tokio::test]
async fn keyed_twins_in_one_tenant_keep_one_key() {
    let actor = test_actor().await;
    for sql in [
        "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
         VALUES ('Bob@a.test', 'Bob', 'Bob', 'bob', 'a.test', '2026-01-01', '2026-01-01')",
        "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
         VALUES ('bob@a.test', 'bob', 'bob', 'bob', 'a.test', '2026-02-01', '2026-02-01')",
        "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
         VALUES ('bob@b.test', 'bob', 'bob', 'bob', 'b.test', '2026-03-01', '2026-03-01')",
    ] {
        execute_sql(&actor, sql).await.expect("keyed twin");
    }
    reconcile_local_accounts(&actor, &[])
        .await
        .expect("reconcile accounts");
    assert_eq!(
        single_text(
            &actor,
            "SELECT localpart_key FROM users WHERE jid = 'bob@a.test'"
        )
        .await
        .as_deref(),
        Some("bob")
    );
    assert_eq!(
        single_text(
            &actor,
            "SELECT localpart_key FROM users WHERE jid = 'Bob@a.test'"
        )
        .await,
        None,
        "the non-canonical twin loses its key"
    );
    assert_eq!(
        single_text(
            &actor,
            "SELECT localpart_key FROM users WHERE jid = 'bob@b.test'"
        )
        .await
        .as_deref(),
        Some("bob")
    );
    // The periodic pass leaves the twin unkeyed.
    super::backfill_account_keys(&actor)
        .await
        .expect("key backfill");
    assert_eq!(
        single_text(
            &actor,
            "SELECT localpart_key FROM users WHERE jid = 'Bob@a.test'"
        )
        .await,
        None
    );
    assert!(local_account_exists(&actor, "bob", "a.test")
        .await
        .expect("lookup"));
}
