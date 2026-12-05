//! XEP-0133 "Delete User" for a tenant that has a database of its own
//! (`TenantStorage` opens one for every tenant but the default).
//!
//! The tenant's database holds its accounts and its ledger of retired JIDs.
//! The serving replicas register their leases and poll for requests in the
//! deployment database only, so the command has to record its request, and
//! wait, there. A command that used the tenant's database would report
//! success while no replica ever saw the request.
#![cfg(feature = "test-support")]

use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;
use waddle_broker_core::identity::TenantId;
use waddle_server::admin::delete_user::{register, FORM_TYPE, NODE};
use waddle_server::auth::retirement::jid_is_retired;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::{Database, Value};
use waddle_server::server::account_session_endings::{ReplicaLease, RequestedEndings};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_services::TenantServicesFactory;
use waddle_server::test_support::{websocket_state_with_tenants, WebSocketState};
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::{Command, NoteType};

const TENANT: &str = "rawkode.chat";
const PASSWORD: &str = "correct horse battery staple";

struct Fixture {
    state: Arc<WebSocketState>,
    registry: CommandRegistry,
    _data: tempfile::TempDir,
}

impl Fixture {
    /// A server whose tenant `rawkode.chat` (owner `rawkode`) runs on a
    /// database file of its own, with the accounts `rawkode`, `alice` and
    /// `bob` in it.
    async fn start() -> Self {
        let manifest = TenantManifestSpec {
            tenant_id: TENANT.to_owned(),
            hostnames: vec!["waddle.rawkode.chat".to_owned()],
            admins: vec![format!("rawkode@{TENANT}")],
            ..Default::default()
        };
        // `academy.test` is another tenant of the server; its `david` is also
        // an administrator of `rawkode.chat`.
        let mut manifest = manifest;
        manifest.admins.push("david@academy.test".to_owned());
        let academy = TenantManifestSpec {
            tenant_id: "academy.test".to_owned(),
            hostnames: vec!["chat.academy.test".to_owned()],
            admins: vec!["david@academy.test".to_owned()],
            ..Default::default()
        };
        let state = websocket_state_with_tenants(&[manifest, academy]).await;
        let data = tempfile::tempdir().expect("data dir");
        let app = &state.deps.app_state;
        let tenant = TenantId::parse(TENANT).expect("tenant id");
        app.open_tenant_services(&TenantServicesFactory::new(data.path()), &tenant)
            .await
            .expect("the tenant's own database opens");
        let runtime = app.tenant_runtime(&tenant).expect("tenant runtime");
        assert!(
            !Arc::ptr_eq(&runtime.db, &app.db_pool),
            "the tenant has a database of its own"
        );
        for localpart in ["rawkode", "alice", "bob"] {
            NativeUserStore::new(runtime.db.global_actor().clone())
                .register(RegisterRequest {
                    username: localpart.to_owned(),
                    domain: TENANT.to_owned(),
                    password: PASSWORD.to_owned(),
                    email: None,
                })
                .await
                .expect("account in the tenant's database");
        }
        let registry = CommandRegistry::new();
        register(&registry, Arc::clone(app)).await;
        Self {
            state,
            registry,
            _data: data,
        }
    }

    fn tenant_db(&self) -> Database {
        let tenant = TenantId::parse(TENANT).expect("tenant id");
        self.state
            .deps
            .app_state
            .tenant_runtime(&tenant)
            .expect("tenant runtime")
            .db
            .global()
            .clone()
    }

    fn tenant_actor(&self) -> kameo::actor::ActorRef<DbActor> {
        let tenant = TenantId::parse(TENANT).expect("tenant id");
        self.state
            .deps
            .app_state
            .tenant_runtime(&tenant)
            .expect("tenant runtime")
            .db
            .global_actor()
            .clone()
    }

    fn deployment_db(&self) -> Database {
        self.state.deps.app_state.db_pool.global().clone()
    }

    async fn delete(&self, caller: &str, accounts: &[&str]) -> CommandResult {
        self.delete_to(caller, None, accounts).await
    }

    /// The Delete User command sent by `caller` to the server JID `to`.
    async fn delete_to(&self, caller: &str, to: Option<&str>, accounts: &[&str]) -> CommandResult {
        let mut field = Field::new("accountjids", FieldType::JidMulti);
        for account in accounts {
            field = field.add_value(*account);
        }
        let form = DataForm::new(FormType::Submit)
            .add_field(Field::form_type(FORM_TYPE))
            .add_field(field);
        self.registry
            .dispatch(CommandContext {
                from: format!("{caller}/desk").parse().expect("caller"),
                authenticated_user_id: Some(caller.to_owned()),
                iq: xmpp_parsers::iq::Iq::Get {
                    from: None,
                    to: to.map(|to| to.parse().expect("to")),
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

async fn count(actor: &kameo::actor::ActorRef<DbActor>, table: &str) -> i64 {
    let row = actor
        .ask(DbQueryOne {
            sql: format!("SELECT count(*) FROM {table}"),
            params: Vec::new(),
        })
        .await
        .expect("count query")
        .expect("count row");
    match row.first() {
        Some(Value::Integer(count)) => *count,
        other => panic!("unexpected count {other:?}"),
    }
}

fn jid(raw: &str) -> jid::BareJid {
    raw.parse().expect("JID")
}

fn warns(result: &CommandResult) -> usize {
    match result {
        CommandResult::Completed { notes, .. } => notes
            .iter()
            .filter(|note| note.note_type == NoteType::Warn)
            .count(),
        _ => panic!("the command did not complete"),
    }
}

#[tokio::test]
async fn a_tenant_with_its_own_database_is_retired_there_and_replicas_see_the_request() {
    let fixture = Fixture::start().await;
    let tenant_db = fixture.tenant_db();
    let deployment_db = fixture.deployment_db();

    // No replica holds a lease in the deployment database: the command
    // retires the account, and warns that nobody confirmed ending sessions.
    let unserved = fixture
        .delete("rawkode@rawkode.chat", &["alice@rawkode.chat"])
        .await;
    assert_eq!(
        warns(&unserved),
        1,
        "with no serving replica the sessions are unconfirmed"
    );
    assert!(jid_is_retired(&tenant_db, &jid("alice@rawkode.chat"))
        .await
        .expect("ledger readable"));
    // The request is where the replicas poll, not in the tenant's database.
    assert_eq!(
        count(
            fixture.state.deps.app_state.db_pool.global_actor(),
            "account_session_ending_requests"
        )
        .await,
        1
    );
    assert_eq!(
        count(&fixture.tenant_actor(), "account_session_ending_requests").await,
        0
    );

    // A serving replica polls the deployment database, as production does.
    let mut lease = ReplicaLease::new();
    lease
        .keep(&deployment_db)
        .await
        .expect("the lease registers");
    let replica: Uuid = lease.replica();
    let mut endings = RequestedEndings::new(replica);
    let state = Arc::clone(&fixture.state);
    let serving = tokio::spawn(async move {
        loop {
            let _ = lease.keep(state.deps.app_state.db_pool.global()).await;
            let _ = endings.run(&state).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    let served = fixture
        .delete("rawkode@rawkode.chat", &["bob@rawkode.chat"])
        .await;
    serving.abort();
    assert_eq!(
        warns(&served),
        0,
        "the serving replica took the tenant's request up and confirmed it"
    );
    assert!(jid_is_retired(&tenant_db, &jid("bob@rawkode.chat"))
        .await
        .expect("ledger readable"));
}

/// An administrator that is an account of another tenant the server hosts
/// retires accounts of the tenant it administers by addressing the command to
/// that tenant's domain: the retirement runs in that tenant's database. It is
/// refused for an account of its own tenant and for a tenant that does not
/// list it.
#[tokio::test]
async fn a_co_hosted_admin_retires_accounts_of_the_tenant_it_administers() {
    let fixture = Fixture::start().await;

    // The tenant the command is addressed to decides: with no address the
    // command is for david's own tenant, which has no such account.
    let unaddressed = fixture
        .delete("david@academy.test", &["alice@rawkode.chat"])
        .await;
    assert!(matches!(unaddressed, CommandResult::Error(_)));
    assert!(
        !jid_is_retired(&fixture.tenant_db(), &jid("alice@rawkode.chat"))
            .await
            .expect("ledger readable")
    );

    // A stranger is forbidden, whoever it is and whatever it addresses.
    let stranger = fixture
        .delete_to(
            "eve@academy.test",
            Some("rawkode.chat"),
            &["alice@rawkode.chat"],
        )
        .await;
    assert!(matches!(stranger, CommandResult::Error(_)));
    assert!(
        !jid_is_retired(&fixture.tenant_db(), &jid("alice@rawkode.chat"))
            .await
            .expect("ledger readable")
    );

    // david administers rawkode.chat: its account is retired in rawkode.chat's
    // database, an account of david's own tenant is not named by the command.
    let wrong_domain = fixture
        .delete_to(
            "david@academy.test",
            Some("rawkode.chat"),
            &["bob@academy.test"],
        )
        .await;
    assert!(matches!(wrong_domain, CommandResult::Error(_)));
    let retired = fixture
        .delete_to(
            "david@academy.test",
            Some("rawkode.chat"),
            &["alice@rawkode.chat"],
        )
        .await;
    assert!(matches!(retired, CommandResult::Completed { .. }));
    assert!(
        jid_is_retired(&fixture.tenant_db(), &jid("alice@rawkode.chat"))
            .await
            .expect("ledger readable")
    );
}
