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
//! once XEP-0133 Delete User retires it on its tenant it cannot sign in at
//! all.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use waddle_broker_core::identity::TenantId;
use waddle_server::admin::delete_user::{register, FORM_TYPE, NODE};
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::{DatabasePool, Value};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_services::TenantServicesFactory;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::Command;

use crate::co_hosted_tenant_federation::Server;

const TENANT: &str = "rawkode.chat";
const TENANT_HOST: &str = "waddle.rawkode.chat";
const ACCOUNT: &str = "rawkode@rawkode.chat";
const PASSWORD: &str = "correct horse battery staple";

fn tenant(tenant_id: &str, host: &str, admins: Vec<String>) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins,
        placement_mode: None,
        hostnames: vec![host.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: TenantFederationSpec::default(),
        rooms: None,
        ..Default::default()
    }
}

struct Fixture {
    server: Server,
    _data: tempfile::TempDir,
}

impl Fixture {
    /// The three-tenant server, `rawkode.chat` on a database of its own with
    /// the account `rawkode` (its administrator) registered there.
    async fn start() -> Self {
        let server = Server::start(&[
            tenant(
                "example.com",
                "example.com",
                vec!["admin@example.com".to_owned()],
            ),
            tenant(TENANT, TENANT_HOST, vec![ACCOUNT.to_owned()]),
            tenant(
                "stranger.test",
                "stranger.test",
                vec!["admin@stranger.test".to_owned()],
            ),
        ])
        .await;
        let data = tempfile::tempdir().expect("data dir");
        let app = &server.state.deps.app_state;
        app.open_tenant_services(
            &TenantServicesFactory::new(data.path()),
            &TenantId::parse(TENANT).expect("tenant id"),
        )
        .await
        .expect("the tenant's own database opens");
        let fixture = Self {
            server,
            _data: data,
        };
        assert!(
            !Arc::ptr_eq(&fixture.tenant_db(), &fixture.deployment_db()),
            "the tenant has a database of its own"
        );
        for username in ["rawkode", "alice"] {
            NativeUserStore::new(fixture.tenant_db().global_actor().clone())
                .register(RegisterRequest {
                    username: username.to_owned(),
                    domain: TENANT.to_owned(),
                    password: PASSWORD.to_owned(),
                    email: None,
                })
                .await
                .expect("account on the tenant's database");
        }
        fixture
    }

    fn tenant_db(&self) -> Arc<DatabasePool> {
        let app = &self.server.state.deps.app_state;
        Arc::clone(
            &app.tenant_runtime(&TenantId::parse(TENANT).expect("tenant id"))
                .expect("tenant runtime")
                .db,
        )
    }

    fn deployment_db(&self) -> Arc<DatabasePool> {
        Arc::clone(&self.server.state.deps.app_state.db_pool)
    }

    /// Sign in as `rawkode` at `domain`, reached at `host`, with SCRAM.
    async fn sign_in(&self, host: &str, domain: &str) -> Result<WsXmppClient, String> {
        self.sign_in_as("rawkode", host, domain).await
    }

    /// Sign in as `username` at `domain`, reached at `host`, with SCRAM.
    async fn sign_in_as(
        &self,
        username: &str,
        host: &str,
        domain: &str,
    ) -> Result<WsXmppClient, String> {
        let mut client = WsXmppClient::connect_with_host(&self.server.url, host).await?;
        client.authenticate(domain, username, PASSWORD).await?;
        Ok(client)
    }

    /// XEP-0133 Delete User of `account`, sent by the tenant's administrator
    /// `ACCOUNT`.
    async fn delete_account(&self, account: &str) -> CommandResult {
        let registry = CommandRegistry::new();
        register(&registry, Arc::clone(&self.server.state.deps.app_state)).await;
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(FORM_TYPE))
            .add_field(Field::new("accountjids", FieldType::JidMulti).add_value(account));
        registry
            .dispatch(CommandContext {
                from: format!("{ACCOUNT}/desk").parse().expect("caller"),
                authenticated_user_id: Some(ACCOUNT.to_owned()),
                iq: xmpp_parsers::iq::Iq::Get {
                    from: None,
                    to: None,
                    id: "delete".to_owned(),
                    payload: xmpp_parsers::ping::Ping.into(),
                },
                command: Command::new(NODE).with_form(form),
                tenant_id: None,
                placement_generation: None,
                cancel_rx: None,
                chunk_tx: None,
            })
            .await
    }
}

/// The rows of `table` whose `column` is `value`.
async fn rows(
    actor: &kameo::actor::ActorRef<DbActor>,
    table: &str,
    column: &str,
    value: &str,
) -> i64 {
    let row = actor
        .ask(DbQueryOne {
            sql: format!("SELECT count(*) FROM {table} WHERE {column} = ?"),
            params: vec![Value::from(value.to_owned())],
        })
        .await
        .expect("count query")
        .expect("count row");
    match row.first() {
        Some(Value::Integer(count)) => *count,
        other => panic!("unexpected count {other:?}"),
    }
}

#[tokio::test]
async fn an_account_signs_in_on_its_tenants_database_and_nowhere_else() {
    let fixture = Fixture::start().await;
    let tenant = fixture.tenant_db();
    let deployment = fixture.deployment_db();

    let client = fixture
        .sign_in(TENANT_HOST, TENANT)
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
        fixture.sign_in("example.com", "example.com").await.is_err(),
        "the default tenant has no such account"
    );
    // Naming the account's own domain on another tenant's host is refused.
    assert!(
        fixture.sign_in("example.com", TENANT).await.is_err(),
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
    let fixture = Fixture::start().await;
    fixture
        .sign_in_as("alice", TENANT_HOST, TENANT)
        .await
        .expect("the account signs in before it is deleted");

    let deleted = fixture.delete_account("alice@rawkode.chat").await;
    assert!(
        matches!(deleted, CommandResult::Completed { .. }),
        "the tenant's administrator deletes the account"
    );
    assert_eq!(
        rows(
            fixture.tenant_db().global_actor(),
            "native_users",
            "username",
            "alice"
        )
        .await,
        0,
        "the credentials are gone from the tenant's database"
    );
    assert!(
        fixture
            .sign_in_as("alice", TENANT_HOST, TENANT)
            .await
            .is_err(),
        "a deleted account cannot sign in"
    );
}
