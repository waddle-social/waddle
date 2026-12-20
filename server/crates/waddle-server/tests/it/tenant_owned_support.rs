//! Shared fixtures of the suites whose tenants keep their state on a
//! database of their own (ADR-0022), and the XEP-0313 archive helpers of
//! the suites that read a sender's archive back.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::sync::Arc;
use std::time::Duration;

use minidom::Element;
use waddle_broker_core::identity::TenantId;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::{DatabasePool, Value};
use waddle_server::server::account_session_endings::{ReplicaLease, RequestedEndings};
use waddle_server::server::tenant_services::TenantServicesFactory;
use waddle_server::test_support::WebSocketState;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::commands::{CommandContext, CommandRegistry, CommandResult};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};
use waddle_xmpp::xep::xep0050::Command;

use crate::co_hosted_tenant_federation::{Client, Server, ARRIVES};

/// The tenant with a database of its own.
pub(crate) const TENANT: &str = "rawkode.chat";
/// The host `TENANT` is served at.
pub(crate) const TENANT_HOST: &str = "waddle.rawkode.chat";
pub(crate) const PASSWORD: &str = "correct horse battery staple";

const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_DATA: &str = "jabber:x:data";

/// A co-hosted server, some of whose tenants run on a database of their own.
pub(crate) struct TenantOwned {
    pub(crate) server: Server,
    _data: tempfile::TempDir,
}

impl TenantOwned {
    /// `server`, with each of `tenants` on a database of its own.
    pub(crate) async fn open(server: Server, tenants: &[&str]) -> Self {
        let data = open_own_databases(&server.state, tenants).await;
        let owned = Self {
            server,
            _data: data,
        };
        for tenant in tenants {
            assert!(
                !Arc::ptr_eq(&owned.tenant_db(tenant), &owned.deployment_db()),
                "{tenant} has a database of its own"
            );
        }
        owned
    }

    pub(crate) fn tenant_db(&self, tenant: &str) -> Arc<DatabasePool> {
        let app = &self.server.state.deps.app_state;
        Arc::clone(
            &app.tenant_runtime(&TenantId::parse(tenant).expect("tenant id"))
                .expect("tenant runtime")
                .db,
        )
    }

    pub(crate) fn deployment_db(&self) -> Arc<DatabasePool> {
        Arc::clone(&self.server.state.deps.app_state.db_pool)
    }

    /// `username@domain`, signed in with SCRAM through `host`.
    pub(crate) async fn sign_in(
        &self,
        host: &str,
        domain: &str,
        username: &str,
    ) -> Result<WsXmppClient, String> {
        let mut client = WsXmppClient::connect_with_host(&self.server.url, host).await?;
        client.authenticate(domain, username, PASSWORD).await?;
        Ok(client)
    }
}

/// Open each of `tenants` of `state` on a database of its own, in the
/// returned directory, which must outlive the databases.
pub(crate) async fn open_own_databases(
    state: &WebSocketState,
    tenants: &[&str],
) -> tempfile::TempDir {
    let data = tempfile::tempdir().expect("data dir");
    open_own_databases_in(state, tenants, data.path()).await;
    data
}

/// [`open_own_databases`] in `data`, which may hold the databases of an
/// earlier server.
pub(crate) async fn open_own_databases_in(
    state: &WebSocketState,
    tenants: &[&str],
    data: &std::path::Path,
) {
    let factory = TenantServicesFactory::new(data);
    for tenant in tenants {
        state
            .deps
            .app_state
            .open_tenant_services(&factory, &TenantId::parse(tenant).expect("tenant id"))
            .await
            .expect("the tenant's own database opens");
    }
}

/// Register `username@domain` with [`PASSWORD`] on `db`.
pub(crate) async fn register(db: &DatabasePool, username: &str, domain: &str) {
    NativeUserStore::new(db.global_actor().clone())
        .register(RegisterRequest {
            username: username.to_owned(),
            domain: domain.to_owned(),
            password: PASSWORD.to_owned(),
            email: None,
        })
        .await
        .expect("register the account");
}

/// The count `sql`, bound to `params`, answers on `actor`.
pub(crate) async fn count(
    actor: &kameo::actor::ActorRef<DbActor>,
    sql: &str,
    params: Vec<Value>,
) -> i64 {
    let row = actor
        .ask(DbQueryOne {
            sql: sql.to_owned(),
            params,
        })
        .await
        .expect("count query")
        .expect("count row");
    match row.first() {
        Some(Value::Integer(count)) => *count,
        other => panic!("unexpected count {other:?}"),
    }
}

/// The rows of `table` whose `column` is `value`.
pub(crate) async fn rows(
    actor: &kameo::actor::ActorRef<DbActor>,
    table: &str,
    column: &str,
    value: &str,
) -> i64 {
    count(
        actor,
        &format!("SELECT count(*) FROM {table} WHERE {column} = ?"),
        vec![Value::from(value.to_owned())],
    )
    .await
}

/// XEP-0133 Delete User of `accounts`, sent by `caller` to the server JID
/// `to`.
pub(crate) async fn delete_user(
    registry: &CommandRegistry,
    caller: &str,
    to: Option<&str>,
    accounts: &[&str],
) -> CommandResult {
    let mut field = Field::new("accountjids", FieldType::JidMulti);
    for account in accounts {
        field = field.add_value(*account);
    }
    let form = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(
            waddle_server::admin::delete_user::FORM_TYPE,
        ))
        .add_field(field);
    registry
        .dispatch(CommandContext {
            from: format!("{caller}/desk").parse().expect("caller"),
            authenticated_user_id: Some(caller.to_owned()),
            iq: xmpp_parsers::iq::Iq::Get {
                from: None,
                to: to.map(|to| to.parse().expect("to")),
                id: "delete".to_owned(),
                payload: xmpp_parsers::ping::Ping.into(),
            },
            command: Command::new(waddle_server::admin::delete_user::NODE).with_form(form),
            tenant_id: None,
            placement_generation: None,
            cancel_rx: None,
            chunk_tx: None,
        })
        .await
}

/// A serving replica of `state`: its lease on, and its polls of, every
/// served account database, as production's timers run them, until the
/// handle is aborted.
pub(crate) fn serve_session_endings(state: &Arc<WebSocketState>) -> tokio::task::JoinHandle<()> {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let mut lease = ReplicaLease::new();
        let mut endings = RequestedEndings::new(lease.replica());
        loop {
            let _ = lease.keep(&state.deps.app_state).await;
            let _ = endings.run(&state).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

/// `client`, after it sends its initial available presence.
pub(crate) async fn online(mut client: Client) -> Client {
    client
        .send(Element::builder("presence", "jabber:client").build())
        .await;
    client
}

pub(crate) fn body(message: &Element) -> Option<String> {
    message
        .get_child("body", "jabber:client")
        .map(Element::text)
}

/// Send a chat message `id` carrying `text` from `from` to `to`, and wait
/// until `recipient` has it; return what the recipient received.
pub(crate) async fn send_and_deliver(
    from: &mut Client,
    recipient: &mut Client,
    to: &str,
    id: &str,
    text: &str,
) -> Element {
    from.send(
        Element::builder("message", "jabber:client")
            .attr(attr!("to"), to)
            .attr(attr!("type"), "chat")
            .attr(attr!("id"), id)
            .append(
                Element::builder("body", "jabber:client")
                    .append(text)
                    .build(),
            )
            .build(),
    )
    .await;
    recipient
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some(text)
        })
        .await
        .expect("the message reaches its recipient")
}

/// The messages a XEP-0313 query of the account's own archive, filtered to
/// the conversation `with`, returns.
pub(crate) async fn archived_with(client: &mut Client, with: &str, id: &str) -> Vec<Element> {
    let form = Element::builder("x", NS_DATA)
        .attr(attr!("type"), "submit")
        .append(
            Element::builder("field", NS_DATA)
                .attr(attr!("var"), "FORM_TYPE")
                .attr(attr!("type"), "hidden")
                .append(Element::builder("value", NS_DATA).append(NS_MAM).build())
                .build(),
        )
        .append(
            Element::builder("field", NS_DATA)
                .attr(attr!("var"), "with")
                .append(Element::builder("value", NS_DATA).append(with).build())
                .build(),
        )
        .build();
    client
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), id)
                .append(
                    Element::builder("query", NS_MAM)
                        .attr(attr!("queryid"), id)
                        .append(form)
                        .build(),
                )
                .build(),
        )
        .await;
    let mut results = Vec::new();
    loop {
        let stanza = client
            .receives(ARRIVES, |stanza| {
                (stanza.name() == "iq" && stanza.attr("id") == Some(id))
                    || (stanza.name() == "message"
                        && stanza
                            .children()
                            .any(|c| c.is("result", NS_MAM) && c.attr("queryid") == Some(id)))
            })
            .await
            .expect("the archive's answer");
        if stanza.name() == "iq" {
            assert_eq!(stanza.attr("type"), Some("result"), "{stanza:?}");
            return results;
        }
        results.extend(
            stanza
                .children()
                .filter(|c| c.is("result", NS_MAM))
                .cloned(),
        );
    }
}

/// The archived message a MAM `<result/>` forwards.
pub(crate) fn forwarded(result: &Element) -> Option<&Element> {
    result
        .get_child("forwarded", NS_FORWARD)?
        .children()
        .find(|child| child.name() == "message")
}
