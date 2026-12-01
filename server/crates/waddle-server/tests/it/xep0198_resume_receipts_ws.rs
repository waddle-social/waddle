//! XEP-0198 §5: post-registration replay settles retained ingress obligations.
//!
//! Receipt storage fails during the original write. Restarting after detach
//! discards the old authority's background retry proofs, so only the durable
//! replay carrier can settle the canonical row on the new connection.

#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use minidom::Element;
use std::time::Duration;
use waddle_server::db::Database;
use waddle_server::sm_persistence::DatabaseSmPersistence;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
use waddle_xmpp::stream_management::SM_NS;
use xmpp_parsers::message::{Id, Message, MessageType};

const ACCOUNTS: &[(&str, &str)] = &[("alice", "resume-receipts-password")];

async fn send(client: &mut WsXmppClient, element: Element) {
    let mut bytes = Vec::new();
    element.write_to(&mut bytes).expect("serialize XML");
    client
        .send(&String::from_utf8(bytes).expect("XML UTF-8"))
        .await
        .expect("send XML");
}

async fn counts(db: &Database) -> (i64, i64, i64) {
    let guard = db.guard().await.expect("database");
    let mut rows = guard
        .query(
            "SELECT (SELECT COUNT(*) FROM ingress_messages), \
         (SELECT COUNT(*) FROM ingress_effect_receipts), \
         (SELECT COUNT(*) FROM ingress_messages WHERE terminal_at IS NOT NULL)",
            (),
        )
        .await
        .expect("receipt state");
    let row = rows.next().await.expect("row").expect("counts");
    (
        row.get(0).expect("canonical rows"),
        row.get(1).expect("receipts"),
        row.get(2).expect("terminal rows"),
    )
}
