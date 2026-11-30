//! One server hosts several tenants (XMPP domains) in one control database.
//! Accounts with the same localpart at two tenants (`alice@a.test`,
//! `alice@b.test`) are two accounts: each tenant's registration, session
//! creation, existence checks and admin listing see only its own.

use kameo::actor::{ActorRef, Spawn};
use serde_json::json;
use waddle_server::admin::users_list::{run_users_list_query, UsersListArgs};
use waddle_server::auth::identity::{IdentityClaims, IdentityService};
use waddle_server::auth::{
    local_account_exists, local_account_jid_exists, AuthProviderConfig, AuthProviderKind,
    AuthProviderTokenEndpointAuthMethod, NativeUserStore, RegisterRequest, Session, SessionManager,
};
use waddle_server::db::actor::{DbActor, DbQuery};
use waddle_server::db::{Database, MigrationRunner, Value};

const A: &str = "a.test";
const B: &str = "b.test";

async fn actor(name: &str) -> ActorRef<DbActor> {
    let db = Database::in_memory(name).await.expect("in-memory sqlite");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("run migrations");
    DbActor::spawn(DbActor::new(db))
}

async fn register(actor: &ActorRef<DbActor>, username: &str, domain: &str) {
    NativeUserStore::new(actor.clone())
        .register(RegisterRequest {
            username: username.to_owned(),
            domain: domain.to_owned(),
            password: format!("{username}-{domain}-password"),
            email: None,
        })
        .await
        .unwrap_or_else(|error| panic!("register {username}@{domain}: {error}"));
}

async fn texts(actor: &ActorRef<DbActor>, sql: &str) -> Vec<String> {
    actor
        .ask(DbQuery {
            sql: sql.to_owned(),
            params: vec![],
        })
        .await
        .expect("query")
        .into_iter()
        .filter_map(|row| match row.into_iter().next() {
            Some(Value::Text(text)) => Some(text),
            _ => None,
        })
        .collect()
}

fn provider() -> AuthProviderConfig {
    AuthProviderConfig {
        id: "idp".to_owned(),
        display_name: "IdP".to_owned(),
        kind: AuthProviderKind::Oidc,
        dynamic_client_registration: false,
        client_id: "client".to_owned(),
        client_secret: String::new(),
        token_endpoint_auth_method: AuthProviderTokenEndpointAuthMethod::NoAuthentication,
        require_dpop: false,
        scopes: vec!["openid".to_owned()],
        issuer: Some("https://idp.test".to_owned()),
        authorization_endpoint: None,
        token_endpoint: None,
        userinfo_endpoint: None,
        jwks_uri: None,
        subject_claim: "sub".to_owned(),
        username_claim: None,
        email_claim: None,
    }
}

fn claims(subject: &str, username: &str, name: &str) -> IdentityClaims {
    IdentityClaims {
        subject: subject.to_owned(),
        issuer: Some("https://idp.test".to_owned()),
        preferred_username: Some(username.to_owned()),
        name: Some(name.to_owned()),
        email: None,
        email_verified: None,
        avatar_url: None,
        raw_claims: json!({"sub": subject, "preferred_username": username}),
    }
}

/// Native accounts `alice@a.test` and `alice@b.test` both register and both
/// sign in: each session creates the account row of its own tenant and
/// resolves to its own account.
#[tokio::test]
async fn native_registration_and_sessions_work_on_both_tenants() {
    let actor = actor("tenant-native-sessions").await;
    register(&actor, "alice", A).await;
    register(&actor, "alice", B).await;

    let sessions = SessionManager::new(actor.clone(), Some(b"tenant-session-key"));
    let session_a = Session::new("alice@a.test", "alice", "alice");
    let session_b = Session::new("alice@b.test", "alice", "alice");
    sessions
        .create_session(&session_a)
        .await
        .expect("session at a.test");
    sessions
        .create_session(&session_b)
        .await
        .expect("session at b.test");

    let resolved_a = sessions
        .get_session(&session_a.id)
        .await
        .expect("get a.test session")
        .expect("a.test session resolves");
    let resolved_b = sessions
        .get_session(&session_b.id)
        .await
        .expect("get b.test session")
        .expect("b.test session resolves");
    assert_eq!(resolved_a.user_jid, "alice@a.test");
    assert_eq!(resolved_b.user_jid, "alice@b.test");

    assert_eq!(
        texts(&actor, "SELECT tenant_id FROM users ORDER BY jid").await,
        vec![A.to_owned(), B.to_owned()],
        "each session's account row is written in its own tenant"
    );
    assert_eq!(
        texts(&actor, "SELECT tenant_id FROM native_users ORDER BY domain").await,
        vec![A.to_owned(), B.to_owned()]
    );
}

/// `alice@a.test` existing says nothing about `alice@b.test`, whichever
/// store holds the account.
#[tokio::test]
async fn existence_checks_see_only_their_own_tenant() {
    let actor = actor("tenant-existence").await;
    let identities = IdentityService::new(actor.clone());
    identities
        .resolve_or_create_user(&provider(), &claims("subject-a", "alice", "Alice A"), A)
        .await
        .expect("alice signs in at a.test");
    register(&actor, "bob", B).await;

    let alice_b: jid::BareJid = "alice@b.test".parse().expect("jid");
    let bob_a: jid::BareJid = "bob@a.test".parse().expect("jid");
    assert!(local_account_exists(&actor, "alice", A)
        .await
        .expect("lookup"));
    assert!(!local_account_exists(&actor, "alice", B)
        .await
        .expect("lookup"));
    assert!(!local_account_jid_exists(&actor, &alice_b, B)
        .await
        .expect("lookup"));
    assert!(local_account_exists(&actor, "bob", B)
        .await
        .expect("lookup"));
    assert!(!local_account_exists(&actor, "bob", A)
        .await
        .expect("lookup"));
    assert!(!local_account_jid_exists(&actor, &bob_a, A)
        .await
        .expect("lookup"));

    identities
        .resolve_or_create_user(&provider(), &claims("subject-b", "alice", "Alice B"), B)
        .await
        .expect("another alice signs in at b.test");
    assert!(local_account_jid_exists(&actor, &alice_b, B)
        .await
        .expect("lookup"));
}

/// The admin Users panel of a tenant lists that tenant's accounts only.
#[tokio::test]
async fn admin_users_list_shows_only_the_requesting_tenant() {
    let actor = actor("tenant-admin-users").await;
    let identities = IdentityService::new(actor.clone());
    identities
        .resolve_or_create_user(&provider(), &claims("subject-a", "alice", "Alice A"), A)
        .await
        .expect("alice at a.test");
    identities
        .resolve_or_create_user(&provider(), &claims("subject-b", "alice", "Alice B"), B)
        .await
        .expect("alice at b.test");
    register(&actor, "carol", B).await;

    let list = |domain: &'static str| {
        let actor = actor.clone();
        async move {
            run_users_list_query(&actor, &[], domain, &UsersListArgs::default())
                .await
                .expect("users list")
                .entries
                .into_iter()
                .map(|entry| (entry.jid.to_string(), entry.display_name))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        list(A).await,
        vec![("alice@a.test".to_owned(), Some("Alice A".to_owned()))]
    );
    assert_eq!(
        list(B).await,
        vec![
            ("alice@b.test".to_owned(), Some("Alice B".to_owned())),
            ("carol@b.test".to_owned(), None),
        ]
    );
}

#[tokio::test]
async fn avatar_source_rows_are_keyed_by_account_jid() {
    use waddle_server::db::actor::DbExecute;

    let actor = actor("avatar_source_by_jid").await;
    let insert = |jid: &'static str| {
        let actor = actor.clone();
        async move {
            actor
                .ask(DbExecute {
                    sql: "INSERT INTO user_avatar_source (user_jid, source) VALUES (?, 'user')"
                        .to_owned(),
                    params: vec![Value::from(jid.to_owned())],
                })
                .await
        }
    };

    insert("alice@a.test").await.expect("a.test row");
    insert("alice@b.test")
        .await
        .expect("the same localpart at another tenant is another row");
    assert!(
        insert("alice@a.test").await.is_err(),
        "one account has one row"
    );
    assert_eq!(
        texts(
            &actor,
            "SELECT user_jid FROM user_avatar_source ORDER BY user_jid"
        )
        .await,
        vec!["alice@a.test".to_owned(), "alice@b.test".to_owned()]
    );
}
