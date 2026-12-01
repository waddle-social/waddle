//! Durable non-reuse of retired account JIDs on a Waddle home (ADR-0020 D8).
//!
//! Retiring an account records its JID in a ledger and removes the account.
//! No provisioning path issues that JID again: native registration refuses
//! it, provisioning at an identity-provider login refuses it and creates no
//! account under any other name (also when the same provider subject returns),
//! session creation creates neither an account row nor a session for it, and
//! the fixed-account bootstrap does not seed it. Retirement and provisioning
//! exclude each other, in both orders; a retirement that cannot lock the
//! account tables in time fails and changes nothing. Retirement also
//! removes what remote senders left for the account: recorded
//! subscription requests, remote PubSub subscription records and offline
//! admissions (gate G18), and the account's offline store under every
//! spelling of its JID.
//!
//! Every case runs on SQLite; the cases that take a store run on PostgreSQL
//! as well, on a database of their own, and the exclusion cases need
//! PostgreSQL. A lane that sets `WADDLE_TEST_REQUIRE_POSTGRES=1` fails them
//! without it. The operator subcommand runs as the server binary.
#![cfg(feature = "test-support")]

// The shared ingress fixture serves several suites; this one uses its
// isolated, migrated database only.
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;

use std::time::{Duration, Instant};

use ingress_support::IngressFixture;
use jid::BareJid;
use kameo::actor::{ActorRef, Spawn};
use serde_json::json;
use waddle_server::auth::identity::IdentityService;
use waddle_server::auth::retirement::{
    jid_is_retired, retire_account, sweep_offline_spellings, OfflineSweepError, RetireAccountError,
};
use waddle_server::auth::{
    AuthError, AuthProviderConfig, AuthProviderKind, AuthProviderTokenEndpointAuthMethod,
    IdentityClaims, NativeUserStore, RegisterRequest, Session, SessionManager,
};
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver, MigrationRunner};
use waddle_server::server::{seed_fixed_test_account, FixedTestAccountConfig};

const DOMAIN: &str = "example.com";

/// A migrated account store on one engine.
struct Store {
    engine: &'static str,
    db: Database,
    actor: ActorRef<DbActor>,
    postgres: Option<IngressFixture>,
}

impl Store {
    async fn sqlite(name: &str) -> Self {
        let db = Database::in_memory(name).await.expect("in-memory database");
        MigrationRunner::single()
            .run(&db)
            .await
            .expect("migrations");
        Self {
            engine: "sqlite",
            actor: DbActor::spawn(DbActor::new(db.clone())),
            db,
            postgres: None,
        }
    }

    fn native(&self) -> NativeUserStore {
        NativeUserStore::new(self.actor.clone())
    }

    async fn count(&self, sql: &str, param: &str) -> i64 {
        let row = self
            .actor
            .ask(DbQueryOne {
                sql: sql.to_owned(),
                params: vec![param.into()],
            })
            .await
            .expect("count query")
            .expect("count row");
        match row.first() {
            Some(waddle_server::db::Value::Integer(count)) => *count,
            other => panic!("unexpected count {other:?}"),
        }
    }

    async fn close(self) {
        drop(self.actor);
        drop(self.db);
        if let Some(fixture) = self.postgres {
            fixture.close().await;
        }
    }
}

fn account(localpart: &str) -> BareJid {
    format!("{localpart}@{DOMAIN}")
        .parse()
        .expect("account JID")
}

fn register(username: &str) -> RegisterRequest {
    RegisterRequest {
        username: username.to_owned(),
        domain: DOMAIN.to_owned(),
        password: "correct-horse-battery".to_owned(),
        email: None,
    }
}

fn provider() -> AuthProviderConfig {
    AuthProviderConfig {
        id: "provider".to_owned(),
        display_name: "Provider".to_owned(),
        kind: AuthProviderKind::Oidc,
        dynamic_client_registration: false,
        client_id: "client".to_owned(),
        client_secret: "secret".to_owned(),
        token_endpoint_auth_method: AuthProviderTokenEndpointAuthMethod::ClientSecretPost,
        require_dpop: false,
        scopes: vec!["openid".to_owned()],
        issuer: Some("https://issuer.example".to_owned()),
        authorization_endpoint: None,
        token_endpoint: None,
        userinfo_endpoint: None,
        jwks_uri: None,
        subject_claim: "sub".to_owned(),
        username_claim: None,
        email_claim: Some("email".to_owned()),
    }
}

fn claims(subject: &str, preferred_username: &str) -> IdentityClaims {
    IdentityClaims {
        subject: subject.to_owned(),
        issuer: Some("https://issuer.example".to_owned()),
        preferred_username: Some(preferred_username.to_owned()),
        name: Some("Example".to_owned()),
        email: None,
        email_verified: None,
        avatar_url: None,
        raw_claims: json!({}),
    }
}

/// Run `waddle-server account retire` with `args` and `env`, and answer its
/// exit code and what it printed.
async fn account_retire(args: &[&str], env: &[(&str, &str)]) -> (i32, serde_json::Value, String) {
    let mut command = tokio::process::Command::new(waddle_ws_test_support::waddle_server_binary());
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().into_owned();
        if key.starts_with("WADDLE_") || key.starts_with("OTEL_") || key.starts_with("PG") {
            command.env_remove(key);
        }
    }
    command
        .args(["account", "retire"])
        .args(args)
        .kill_on_drop(true);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = tokio::time::timeout(Duration::from_secs(120), command.output())
        .await
        .expect("the subcommand exits")
        .expect("the subcommand runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let printed = serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null);
    (
        output.status.code().expect("exit code"),
        printed,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn the_operator_subcommand_retires_an_account_on_sqlite() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("waddle.db");
    let db = Database::from_config(
        "retire-cli",
        &DatabaseConfig::new(
            DatabaseDriver::Sqlite,
            format!("sqlite://{}?mode=rwc", path.display()),
        ),
    )
    .await
    .expect("SQLite database");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("migrations");
    let actor = DbActor::spawn(DbActor::new(db.clone()));
    let native = NativeUserStore::new(actor.clone());
    native.register(register("heidi")).await.expect("register");

    let file = path.to_string_lossy().into_owned();
    let (code, printed, stderr) = account_retire(
        &["--jid", "heidi@example.com", "--sqlite-database", &file],
        &[],
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(printed["jid"], "heidi@example.com");
    assert_eq!(printed["newly_retired"], true);
    assert_eq!(printed["native_accounts_removed"], 1);
    assert_eq!(printed["offline_spellings_removed"], 0);
    assert!(matches!(
        native.register(register("heidi")).await,
        Err(AuthError::JidRetired)
    ));

    // Repeating it reports the JID as already retired; a JID without a
    // localpart and a missing file are usage errors that change nothing.
    let (code, printed, _) = account_retire(
        &["--jid", "heidi@example.com", "--sqlite-database", &file],
        &[],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(printed["newly_retired"], false);
    assert_eq!(printed["offline_spellings_removed"], 0);
    let (code, _, _) =
        account_retire(&["--jid", "example.com", "--sqlite-database", &file], &[]).await;
    assert_eq!(code, 2);
    let missing = directory.path().join("absent.db");
    let (code, _, _) = account_retire(
        &[
            "--jid",
            "ivan@example.com",
            "--sqlite-database",
            &missing.to_string_lossy(),
        ],
        &[],
    )
    .await;
    assert_eq!(code, 2);
    assert!(!missing.exists());
    drop((native, actor, db));
}
