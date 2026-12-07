//! The ingress of a tenant with a database of its own commits to that
//! database (ADR-0022; XEP-0313).
//!
//! The server hosts three tenants on the one WebSocket endpoint, routed by
//! the HTTP `Host` of the upgrade: `example.com` (the default tenant, on the
//! deployment database), `rawkode.chat` (served at `waddle.rawkode.chat`)
//! and `stranger.test`, each of the last two with a database of its own.
//! A direct message between two accounts of `rawkode.chat` is journalled and
//! archived on that tenant's database, where a XEP-0313 query of a later
//! session of the sender finds it, and nothing of it reaches the deployment
//! database. A direct message from `rawkode.chat` to `stranger.test`, which
//! the two tenants exchange as remote servers through the in-process S2S
//! loopback, leaves the sender's copy on the sender's tenant database and
//! the recipient's, which the recipient's tenant journals when it accepts
//! the message, on the recipient's.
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
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::{DatabasePool, Value};
use waddle_server::server::tenant_services::TenantServicesFactory;

use crate::co_hosted_tenant_federation::{Client, Server, ARRIVES};

const TENANT: &str = "rawkode.chat";
const TENANT_HOST: &str = "waddle.rawkode.chat";
const OTHER: &str = "stranger.test";
const SENDER: &str = "rawkode@rawkode.chat";
const PEER: &str = "friend@rawkode.chat";
const STRANGER: &str = "visitor@stranger.test";

const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_DATA: &str = "jabber:x:data";

/// How long a case waits for a write that lands after delivery.
const SETTLES: Duration = Duration::from_secs(10);

struct Fixture {
    server: Server,
    _data: tempfile::TempDir,
}

impl Fixture {
    /// The three-tenant server, `rawkode.chat` and `stranger.test` each on
    /// a database of its own.
    async fn start() -> Self {
        let server = Server::hosting().await;
        let data = tempfile::tempdir().expect("data dir");
        let factory = TenantServicesFactory::new(data.path());
        for tenant in [TENANT, OTHER] {
            server
                .state
                .deps
                .app_state
                .open_tenant_services(&factory, &TenantId::parse(tenant).expect("tenant id"))
                .await
                .expect("the tenant's own database opens");
        }
        let fixture = Self {
            server,
            _data: data,
        };
        for tenant in [TENANT, OTHER] {
            assert!(
                !Arc::ptr_eq(&fixture.tenant_db(tenant), &fixture.deployment_db()),
                "{tenant} has a database of its own"
            );
        }
        fixture
    }

    fn tenant_db(&self, tenant: &str) -> Arc<DatabasePool> {
        let app = &self.server.state.deps.app_state;
        Arc::clone(
            &app.tenant_runtime(&TenantId::parse(tenant).expect("tenant id"))
                .expect("tenant runtime")
                .db,
        )
    }

    fn deployment_db(&self) -> Arc<DatabasePool> {
        Arc::clone(&self.server.state.deps.app_state.db_pool)
    }

    /// `localpart@rawkode.chat` on `resource`, available.
    async fn tenant_account(&self, localpart: &str, resource: &str) -> Client {
        online(
            self.server
                .client(TENANT_HOST, TENANT, localpart, resource)
                .await,
        )
        .await
    }
}

async fn online(mut client: Client) -> Client {
    client
        .send(Element::builder("presence", "jabber:client").build())
        .await;
    client
}

fn body(message: &Element) -> Option<String> {
    message
        .get_child("body", "jabber:client")
        .map(Element::text)
}

/// Send a chat message carrying `text` from `from` to `to`, and wait until
/// `recipient` has it.
async fn send_and_deliver(from: &mut Client, recipient: &mut Client, to: &str, text: &str) {
    from.send(
        Element::builder("message", "jabber:client")
            .attr(attr!("to"), to)
            .attr(attr!("type"), "chat")
            .attr(attr!("id"), "tenant-dm")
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
        .expect("the message reaches its recipient");
}

/// The archived messages of `archive` carrying `text` on `db`.
async fn archived(db: &DatabasePool, archive: &str, text: &str) -> i64 {
    count(
        db.global_actor(),
        "SELECT count(*) FROM mam_messages WHERE room_jid = ? AND body = ?",
        vec![
            Value::from(archive.to_owned()),
            Value::from(text.to_owned()),
        ],
    )
    .await
}

/// Every archived message carrying `text` on `db`.
async fn archived_anywhere(db: &DatabasePool, text: &str) -> i64 {
    count(
        db.global_actor(),
        "SELECT count(*) FROM mam_messages WHERE body = ?",
        vec![Value::from(text.to_owned())],
    )
    .await
}

/// The ingress journal's canonical messages on `db`.
async fn journalled(db: &DatabasePool) -> i64 {
    count(
        db.global_actor(),
        "SELECT count(*) FROM ingress_messages",
        Vec::new(),
    )
    .await
}

async fn count(actor: &kameo::actor::ActorRef<DbActor>, sql: &str, params: Vec<Value>) -> i64 {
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

/// Wait until `archive` has `expected` archived messages carrying `text` on
/// `db`, and return how many it has then.
async fn settle(db: &DatabasePool, archive: &str, text: &str, expected: i64) -> i64 {
    let deadline = tokio::time::Instant::now() + SETTLES;
    loop {
        let found = archived(db, archive, text).await;
        if found >= expected || tokio::time::Instant::now() >= deadline {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The messages a XEP-0313 query of the account's own archive, filtered to
/// the conversation `with`, returns.
async fn archive_query(client: &mut Client, with: &str, id: &str) -> Vec<Element> {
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
fn forwarded(result: &Element) -> Option<&Element> {
    result
        .get_child("forwarded", NS_FORWARD)?
        .children()
        .find(|child| child.name() == "message")
}

#[tokio::test]
async fn a_direct_message_within_a_tenant_is_archived_on_its_database() {
    const TEXT: &str = "kept on the tenant's own database";
    let fixture = Fixture::start().await;
    let tenant = fixture.tenant_db(TENANT);
    let deployment = fixture.deployment_db();
    let mut sender = fixture.tenant_account("rawkode", "web").await;
    let mut peer = fixture.tenant_account("friend", "desk").await;

    send_and_deliver(&mut sender, &mut peer, PEER, TEXT).await;

    assert_eq!(
        settle(&tenant, SENDER, TEXT, 1).await,
        1,
        "the sender's copy is archived on the tenant's database"
    );
    assert_eq!(
        settle(&tenant, PEER, TEXT, 1).await,
        1,
        "the recipient's copy is archived on the tenant's database"
    );
    assert_eq!(
        archived_anywhere(&deployment, TEXT).await,
        0,
        "nothing of it is archived on the deployment database"
    );
    assert!(
        journalled(&tenant).await > 0,
        "the ingress journal is on the tenant's database"
    );
    assert_eq!(
        journalled(&deployment).await,
        0,
        "the deployment database journals nothing of the tenant"
    );

    // A later session of the sender, after a reload, finds the message in
    // its archive.
    drop(sender);
    let mut later = fixture.tenant_account("rawkode", "phone").await;
    let results = archive_query(&mut later, PEER, "mam-after-reconnect").await;
    let found = results
        .iter()
        .find(|result| forwarded(result).and_then(body).as_deref() == Some(TEXT))
        .unwrap_or_else(|| panic!("the sender's archive holds the message: {results:?}"));
    let message = forwarded(found).expect("the archived message");
    assert_eq!(message.attr("to"), Some(PEER), "{found:?}");
}

#[tokio::test]
async fn a_direct_message_between_tenants_is_archived_on_each_tenants_database() {
    const TEXT: &str = "from one tenant's database to another's";
    let fixture = Fixture::start().await;
    let sender_db = fixture.tenant_db(TENANT);
    let recipient_db = fixture.tenant_db(OTHER);
    let deployment = fixture.deployment_db();
    let mut sender = fixture.tenant_account("rawkode", "web").await;
    let mut stranger = online(fixture.server.client(OTHER, OTHER, "visitor", "web").await).await;

    send_and_deliver(&mut sender, &mut stranger, STRANGER, TEXT).await;

    assert_eq!(
        settle(&sender_db, SENDER, TEXT, 1).await,
        1,
        "the sender's copy is archived on the sender's tenant database"
    );
    assert_eq!(
        settle(&recipient_db, STRANGER, TEXT, 1).await,
        1,
        "the recipient's copy is archived on the recipient's tenant database"
    );
    assert_eq!(
        archived(&sender_db, STRANGER, TEXT).await,
        0,
        "the recipient's copy is not on the sender's tenant database"
    );
    assert_eq!(
        archived(&recipient_db, SENDER, TEXT).await,
        0,
        "the sender's copy is not on the recipient's tenant database"
    );
    assert_eq!(
        archived_anywhere(&deployment, TEXT).await,
        0,
        "nothing of it is archived on the deployment database"
    );
    // The sender's half of a message to another server is archived outside
    // the ingress journal (`unserved_route`); the recipient's tenant commits
    // the message it accepts through the loopback.
    assert!(
        journalled(&recipient_db).await > 0,
        "the recipient's tenant journals the message it accepted"
    );
    assert_eq!(
        journalled(&deployment).await,
        0,
        "the deployment database journals nothing of either tenant"
    );
}
