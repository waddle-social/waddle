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

use std::ops::Deref;
use std::time::Duration;

use waddle_server::db::{DatabasePool, Value};

use crate::co_hosted_tenant_federation::{Client, Server};
use crate::tenant_owned_support::{
    archived_with, body, count, forwarded, online, send_and_deliver, TenantOwned, TENANT,
    TENANT_HOST,
};

const OTHER: &str = "stranger.test";
const SENDER: &str = "rawkode@rawkode.chat";
const PEER: &str = "friend@rawkode.chat";
const STRANGER: &str = "visitor@stranger.test";
/// The id of each direct message a case sends.
const MESSAGE_ID: &str = "tenant-dm";

/// How long a case waits for a write that lands after delivery.
const SETTLES: Duration = Duration::from_secs(10);

struct Fixture(TenantOwned);

impl Deref for Fixture {
    type Target = TenantOwned;

    fn deref(&self) -> &TenantOwned {
        &self.0
    }
}

impl Fixture {
    /// The three-tenant server, `rawkode.chat` and `stranger.test` each on
    /// a database of its own.
    async fn start() -> Self {
        Self(TenantOwned::open(Server::hosting().await, &[TENANT, OTHER]).await)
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

#[tokio::test]
async fn a_direct_message_within_a_tenant_is_archived_on_its_database() {
    const TEXT: &str = "kept on the tenant's own database";
    let fixture = Fixture::start().await;
    let tenant = fixture.tenant_db(TENANT);
    let deployment = fixture.deployment_db();
    let mut sender = fixture.tenant_account("rawkode", "web").await;
    let mut peer = fixture.tenant_account("friend", "desk").await;

    send_and_deliver(&mut sender, &mut peer, PEER, MESSAGE_ID, TEXT).await;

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
    let results = archived_with(&mut later, PEER, "mam-after-reconnect").await;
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

    send_and_deliver(&mut sender, &mut stranger, STRANGER, MESSAGE_ID, TEXT).await;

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
