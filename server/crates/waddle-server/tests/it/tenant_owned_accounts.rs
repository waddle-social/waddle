//! Accounts and their sign-in sessions live on the database of the tenant
//! that owns them (ADR-0022).
//!
//! The server hosts three tenants on the one WebSocket endpoint, routed by
//! the HTTP `Host` of the upgrade: `example.com` (the default tenant, on the
//! deployment database), `rawkode.chat` (served at `waddle.rawkode.chat`)
//! with a database of its own, and `stranger.test`. An account of
//! `rawkode.chat` is registered on its tenant's database only, signs in with
//! SCRAM there, and leaves its credentials and session rows there and not on
//! the deployment database. It cannot sign in through another tenant, and
//! once XEP-0133 Delete User retires it on its tenant its open stream ends,
//! it cannot sign in at all, and the retirement is recorded on its tenant's
//! database only.
#![cfg(feature = "test-support")]

use std::ops::Deref;
use std::sync::Arc;

use waddle_server::admin::delete_user::register as register_delete_user;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_xmpp::commands::{CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0050::NoteType;

use crate::co_hosted_tenant_federation::{tenant, Server, ARRIVES};
use crate::tenant_owned_support::{
    delete_user, register, rows, serve_session_endings, TenantOwned, TENANT, TENANT_HOST,
};

const ACCOUNT: &str = "rawkode@rawkode.chat";

struct Fixture(TenantOwned);

impl Deref for Fixture {
    type Target = TenantOwned;

    fn deref(&self) -> &TenantOwned {
        &self.0
    }
}

impl Fixture {
    /// The three-tenant server, `rawkode.chat` on a database of its own with
    /// the account `rawkode` (its administrator) registered there.
    async fn start() -> Self {
        let server = Server::start(&[
            tenant("example.com", "example.com"),
            TenantManifestSpec {
                admins: vec![ACCOUNT.to_owned()],
                ..tenant(TENANT, TENANT_HOST)
            },
            tenant("stranger.test", "stranger.test"),
        ])
        .await;
        let fixture = Self(TenantOwned::open(server, &[TENANT]).await);
        for username in ["rawkode", "alice"] {
            register(&fixture.tenant(), username, TENANT).await;
        }
        fixture
    }

    fn tenant(&self) -> Arc<waddle_server::db::DatabasePool> {
        self.tenant_db(TENANT)
    }

    /// XEP-0133 Delete User of `account`, sent by the tenant's administrator
    /// `ACCOUNT`.
    async fn delete_account(&self, account: &str) -> CommandResult {
        let registry = CommandRegistry::new();
        register_delete_user(&registry, Arc::clone(&self.server.state.deps.app_state)).await;
        delete_user(&registry, ACCOUNT, None, &[account]).await
    }
}

#[tokio::test]
async fn an_account_signs_in_on_its_tenants_database_and_nowhere_else() {
    let fixture = Fixture::start().await;
    let tenant = fixture.tenant();
    let deployment = fixture.deployment_db();

    let client = fixture
        .sign_in(TENANT_HOST, TENANT, "rawkode")
        .await
        .expect("the account signs in at its own tenant");
    drop(client);

    // The credentials, any account row and the SCRAM session row are the
    // tenant's own.
    assert_eq!(
        rows(tenant.global_actor(), "native_users", "username", "rawkode").await,
        1
    );
    assert_eq!(
        rows(
            deployment.global_actor(),
            "native_users",
            "username",
            "rawkode"
        )
        .await,
        0
    );
    assert_eq!(
        rows(deployment.global_actor(), "users", "jid", ACCOUNT).await,
        0,
        "no account row on the deployment database"
    );
    assert!(
        rows(tenant.global_actor(), "sessions", "user_jid", ACCOUNT).await >= 1,
        "the SCRAM session row is on the tenant's database"
    );
    assert_eq!(
        rows(deployment.global_actor(), "sessions", "user_jid", ACCOUNT).await,
        0,
        "no session row on the deployment database"
    );
}

#[tokio::test]
async fn an_account_cannot_sign_in_through_another_tenant() {
    let fixture = Fixture::start().await;

    // `example.com` keeps its accounts on the deployment database, which
    // knows no `rawkode`.
    assert!(
        fixture
            .sign_in("example.com", "example.com", "rawkode")
            .await
            .is_err(),
        "the default tenant has no such account"
    );
    // Naming the account's own domain on another tenant's host is refused.
    assert!(
        fixture
            .sign_in("example.com", TENANT, "rawkode")
            .await
            .is_err(),
        "another tenant's host does not serve the account's domain"
    );
    assert_eq!(
        rows(
            fixture.deployment_db().global_actor(),
            "sessions",
            "user_jid",
            ACCOUNT
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_deleted_account_no_longer_signs_in() {
    const ALICE: &str = "alice@rawkode.chat";
    let fixture = Fixture::start().await;
    let mut alice = fixture
        .server
        .client(TENANT_HOST, TENANT, "alice", "desk")
        .await;

    let serving = serve_session_endings(&fixture.server.state);
    let deleted = fixture.delete_account(ALICE).await;
    serving.abort();
    let CommandResult::Completed { notes, .. } = deleted else {
        panic!("the tenant's administrator deletes the account");
    };
    assert!(
        notes.iter().all(|note| note.note_type != NoteType::Warn),
        "a serving replica confirmed ending the account's sessions: {notes:?}"
    );
    // The open stream is told why it ends (RFC 6120 §4.9.3.12).
    assert!(
        alice
            .receives(ARRIVES, |frame| {
                frame.is("error", waddle_xmpp::ns::STREAM)
                    && frame.has_child("not-authorized", waddle_xmpp::ns::STREAMS)
            })
            .await
            .is_some(),
        "the deleted account's stream ends with not-authorized"
    );

    let tenant = fixture.tenant();
    let deployment = fixture.deployment_db();
    assert_eq!(
        rows(tenant.global_actor(), "native_users", "username", "alice").await,
        0,
        "the credentials are gone from the tenant's database"
    );
    // The ledger row and the request the replicas act on are the tenant's
    // only: the deployment database holds nothing of the retirement.
    for (table, column) in [
        ("retired_account_jids", "jid_key"),
        ("account_session_ending_requests", "account_jid"),
    ] {
        assert_eq!(
            rows(tenant.global_actor(), table, column, ALICE).await,
            1,
            "{table} on the tenant's database"
        );
        assert_eq!(
            rows(deployment.global_actor(), table, column, ALICE).await,
            0,
            "{table} on the deployment database"
        );
    }
    assert!(
        fixture.sign_in(TENANT_HOST, TENANT, "alice").await.is_err(),
        "a deleted account cannot sign in"
    );
}
