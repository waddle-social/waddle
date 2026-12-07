//! XEP-0198 stream-management state lives on the database of the tenant
//! that owns the stream's account (ADR-0022).
//!
//! The server hosts three tenants on the one WebSocket endpoint, routed by
//! the HTTP `Host` of the upgrade: `example.com` (the default tenant, on the
//! deployment database), `rawkode.chat` (served at `waddle.rawkode.chat`)
//! with a database of its own, and `stranger.test`. A resumable stream of an
//! account of `rawkode.chat` keeps its durable session, its account binding
//! and its detached resource snapshot on its tenant's database and none on
//! the deployment's. A lost transport detaches it there and a resume at the
//! tenant takes it up again; the same resume token presented through
//! another tenant names no session.
#![cfg(feature = "test-support")]

use std::ops::Deref;
use std::time::Duration;

use minidom::Element;
use waddle_server::db::actor::{DbActor, DbQueryOne};
use waddle_server::db::Value;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::stream_management::SM_NS;

use crate::co_hosted_tenant_federation::Server;
use crate::tenant_owned_support::{register, rows, TenantOwned, TENANT, TENANT_HOST};

const RESOURCE: &str = "rawkode@rawkode.chat/phone";

/// `sm_durable_sessions.state` of a session a connection owns.
const STATE_LIVE: i64 = 1;
/// `sm_durable_sessions.state` of a session waiting for a resume.
const STATE_DETACHED: i64 = 2;

/// An owned attribute name for the element builder.
macro_rules! nc {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

struct Fixture(TenantOwned);

impl Deref for Fixture {
    type Target = TenantOwned;

    fn deref(&self) -> &TenantOwned {
        &self.0
    }
}

impl Fixture {
    /// The three-tenant server, `rawkode.chat` on a database of its own with
    /// the account `rawkode` registered there, and `bob` of the default
    /// tenant on the deployment database.
    async fn start() -> Self {
        let fixture = Self(TenantOwned::open(Server::hosting().await, &[TENANT]).await);
        register(&fixture.tenant_db(TENANT), "rawkode", TENANT).await;
        register(&fixture.deployment_db(), "bob", "example.com").await;
        fixture
    }

    /// `username@domain`, signed in with SCRAM through `host`.
    async fn signed_in(&self, host: &str, domain: &str, username: &str) -> WsXmppClient {
        self.sign_in(host, domain, username)
            .await
            .expect("authenticate")
    }

    /// `rawkode` with a resumable stream on `phone`; returns the client and
    /// its resume token.
    async fn resumable_stream(&self) -> (WsXmppClient, String) {
        let mut client = self.signed_in(TENANT_HOST, TENANT, "rawkode").await;
        assert_eq!(client.bind("phone").await.expect("bind"), RESOURCE);
        send(
            &mut client,
            sm("enable").attr(nc!("resume"), "true").build(),
        )
        .await;
        let enabled = recv_sm(&mut client, "enabled").await;
        let token = enabled.attr("id").expect("resume token").to_owned();
        (client, token)
    }

    /// The `(state, generation)` of the durable session of `RESOURCE`,
    /// once `accept` holds for it on the tenant's database.
    async fn wait_for_session(&self, accept: impl Fn(i64) -> bool) -> (i64, i64) {
        let tenant = self.tenant_db(TENANT);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(session) = session(tenant.global_actor()).await {
                    if accept(session.0) {
                        return session;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the durable session reaches the expected state")
    }
}

fn sm(name: &str) -> minidom::ElementBuilder {
    Element::builder(name, SM_NS)
}

fn resume(previd: &str) -> Element {
    sm("resume")
        .attr(nc!("previd"), previd)
        .attr(nc!("h"), "0")
        .build()
}

async fn send(client: &mut WsXmppClient, element: Element) {
    let mut bytes = Vec::new();
    element.write_to(&mut bytes).expect("serialize");
    client
        .send(&String::from_utf8(bytes).expect("UTF-8"))
        .await
        .expect("send");
}

async fn recv_sm(client: &mut WsXmppClient, name: &str) -> Element {
    let frame = client
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.is(name, SM_NS))
        })
        .await
        .unwrap_or_else(|error| panic!("no <{name}/>: {error}"));
    frame.parse().expect("server XML")
}

/// The `(state, generation)` of the durable session of `RESOURCE`.
async fn session(actor: &kameo::actor::ActorRef<DbActor>) -> Option<(i64, i64)> {
    let row = actor
        .ask(DbQueryOne {
            sql: "SELECT state, generation FROM sm_durable_sessions WHERE full_jid = ?".to_owned(),
            params: vec![Value::from(RESOURCE.to_owned())],
        })
        .await
        .expect("session query")?;
    match (row.first(), row.get(1)) {
        (Some(Value::Integer(state)), Some(Value::Integer(generation))) => {
            Some((*state, *generation))
        }
        other => panic!("unexpected session row {other:?}"),
    }
}

#[tokio::test]
async fn an_enabled_stream_keeps_its_state_on_its_tenants_database() {
    let fixture = Fixture::start().await;
    let (_client, _token) = fixture.resumable_stream().await;
    let tenant = fixture.tenant_db(TENANT);
    let deployment = fixture.deployment_db();

    assert_eq!(
        fixture.wait_for_session(|state| state == STATE_LIVE).await,
        (STATE_LIVE, 1),
        "the durable session is on the tenant's database"
    );
    assert_eq!(
        rows(
            tenant.global_actor(),
            "account_resource_bindings",
            "full_jid",
            RESOURCE
        )
        .await,
        1,
        "the resource binding is beside the session it references"
    );
    for table in ["sm_durable_sessions", "account_resource_bindings"] {
        assert_eq!(
            rows(deployment.global_actor(), table, "full_jid", RESOURCE).await,
            0,
            "no {table} row on the deployment database"
        );
    }
}

#[tokio::test]
async fn a_detached_stream_resumes_at_its_tenant() {
    let fixture = Fixture::start().await;
    let (client, token) = fixture.resumable_stream().await;
    drop(client);
    assert_eq!(
        fixture
            .wait_for_session(|state| state == STATE_DETACHED)
            .await,
        (STATE_DETACHED, 1)
    );
    // The detached resource snapshot is the tenant's too.
    assert_eq!(
        rows(
            fixture.tenant_db(TENANT).global_actor(),
            "sm_sessions",
            "full_jid",
            RESOURCE
        )
        .await,
        1
    );
    for table in ["sm_sessions", "sm_durable_sessions"] {
        assert_eq!(
            rows(
                fixture.deployment_db().global_actor(),
                table,
                "full_jid",
                RESOURCE
            )
            .await,
            0,
            "no {table} row on the deployment database"
        );
    }

    let mut client = fixture.signed_in(TENANT_HOST, TENANT, "rawkode").await;
    send(&mut client, resume(&token)).await;
    let resumed = recv_sm(&mut client, "resumed").await;
    assert_eq!(resumed.attr("previd"), Some(token.as_str()));
    assert_eq!(
        fixture.wait_for_session(|state| state == STATE_LIVE).await,
        (STATE_LIVE, 2),
        "the resume committed the next generation on the tenant's database"
    );
}

#[tokio::test]
async fn a_stream_does_not_resume_through_another_tenant() {
    let fixture = Fixture::start().await;
    let (client, token) = fixture.resumable_stream().await;
    drop(client);
    fixture
        .wait_for_session(|state| state == STATE_DETACHED)
        .await;

    // The default tenant's authority is the deployment database, which
    // holds no session of `rawkode.chat`.
    let mut bob = fixture.signed_in("example.com", "example.com", "bob").await;
    send(&mut bob, resume(&token)).await;
    let failed = recv_sm(&mut bob, "failed").await;
    assert!(
        failed
            .get_child("item-not-found", "urn:ietf:params:xml:ns:xmpp-stanzas")
            .is_some(),
        "the token names no session at another tenant: {failed:?}"
    );
    assert_eq!(
        session(fixture.tenant_db(TENANT).global_actor()).await,
        Some((STATE_DETACHED, 1)),
        "the tenant's session is untouched"
    );

    // It still resumes at its own tenant.
    let mut client = fixture.signed_in(TENANT_HOST, TENANT, "rawkode").await;
    send(&mut client, resume(&token)).await;
    recv_sm(&mut client, "resumed").await;
}
