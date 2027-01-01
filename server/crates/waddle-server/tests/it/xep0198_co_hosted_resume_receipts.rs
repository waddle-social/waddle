//! XEP-0198 §5 resumption of a guest in a room of a co-hosted tenant: the
//! receipts of the replayed room messages are settled, and leave nothing
//! that holds back the receipts of the guest's own tenant (#3792).
//!
//! `example.com` hosts the room, `rawkode.chat` the guest, and each has a
//! database of its own (ADR-0022). The room's message is journalled on the
//! room's tenant, while the guest's session is retained on the guest's.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::time::Duration;

use minidom::Element;
use waddle_server::db::{DatabasePool, Value};
use waddle_server::test_support::{make_deployment_owner, retained_frame_receipts};
use waddle_xmpp::stream_management::SM_NS;

use crate::co_hosted_tenant_federation::{Client, Server, ARRIVES};
use crate::tenant_owned_support::{body, count, online, TenantOwned, TENANT, TENANT_HOST};

const HOST: &str = "example.com";
const ROOM: &str = "lounge@muc.example.com";
const GUEST: &str = "rawkode@rawkode.chat/web";
const TEXT: &str = "said while the guest was away";

/// Poll `sql`, bound to `param`, on `db` until it counts at least one row.
async fn appears(db: &DatabasePool, sql: &str, param: &str) {
    tokio::time::timeout(ARRIVES, async {
        while count(db.global_actor(), sql, vec![Value::from(param.to_owned())]).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no row: {sql}"));
}

/// Enable a resumable stream and return its resume token.
async fn enable(client: &mut Client) -> String {
    client
        .send(
            Element::builder("enable", SM_NS)
                .attr(attr!("resume"), "true")
                .build(),
        )
        .await;
    client
        .receives(ARRIVES, |frame| frame.is("enabled", SM_NS))
        .await
        .expect("enabled")
        .attr("id")
        .expect("resume token")
        .to_owned()
}

#[tokio::test]
async fn a_resumed_guest_settles_the_receipts_of_the_rooms_tenant() {
    let fixture = TenantOwned::open(Server::hosting().await, &[TENANT]).await;
    let state = &fixture.server.state;
    make_deployment_owner(state, "alice").await;
    let mut alice = online(fixture.server.client(HOST, HOST, "alice", "desk").await).await;
    alice.join(ROOM, "alice").await;
    let mut guest = online(
        fixture
            .server
            .client(TENANT_HOST, TENANT, "rawkode", "web")
            .await,
    )
    .await;
    let token = enable(&mut guest).await;
    guest.join(ROOM, "rawkode").await;

    // Lose only the transport: the session stays resumable.
    drop(guest);
    let tenant = fixture.tenant_db(TENANT);
    appears(
        &tenant,
        "SELECT count(*) FROM sm_durable_sessions \
         WHERE full_jid = ? AND detached_at_ms IS NOT NULL",
        GUEST,
    )
    .await;
    alice
        .send(
            Element::builder("message", "jabber:client")
                .attr(attr!("to"), ROOM)
                .attr(attr!("type"), "groupchat")
                .attr(attr!("id"), "while-away")
                .append(
                    Element::builder("body", "jabber:client")
                        .append(TEXT)
                        .build(),
                )
                .build(),
        )
        .await;
    appears(
        &tenant,
        "SELECT count(*) FROM sm_unacked \
         WHERE instr(stanza_xml, ?) > 0 AND length(ingress_receipts) > 0",
        TEXT,
    )
    .await;

    let mut resumed = Client(
        fixture
            .sign_in(TENANT_HOST, TENANT, "rawkode")
            .await
            .expect("sign in again"),
    );
    resumed
        .send(
            Element::builder("resume", SM_NS)
                .attr(attr!("previd"), token.as_str())
                .attr(attr!("h"), "0")
                .build(),
        )
        .await;
    resumed
        .receives(ARRIVES, |frame| {
            frame.name() == "message" && body(frame).as_deref() == Some(TEXT)
        })
        .await
        .expect("the room's message is replayed");

    // The room's tenant settles the message without the guest's session.
    appears(
        &fixture.deployment_db(),
        "SELECT count(*) FROM ingress_messages m \
         JOIN mam_messages a ON a.body = ? \
         WHERE m.terminal_at IS NOT NULL AND NOT EXISTS ( \
             SELECT 1 FROM ingress_effect_intents i WHERE i.message_key = m.message_key \
             AND NOT EXISTS (SELECT 1 FROM ingress_effect_receipts r \
                 WHERE r.message_key = i.message_key AND r.kind = i.kind \
                   AND r.semantic_identity_hash = i.semantic_identity_hash))",
        TEXT,
    )
    .await;
    assert_eq!(
        count(
            fixture.deployment_db().global_actor(),
            "SELECT count(*) FROM ingress_messages WHERE terminal_at IS NULL",
            Vec::new(),
        )
        .await,
        0,
        "every message of the room's tenant is settled"
    );

    let drained = tokio::time::timeout(Duration::from_secs(5), async {
        while retained_frame_receipts(state, TENANT) > 0 || retained_frame_receipts(state, HOST) > 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        drained.is_ok(),
        "receipts are retried forever: {} on the guest's tenant, {} on the room's",
        retained_frame_receipts(state, TENANT),
        retained_frame_receipts(state, HOST),
    );
}
