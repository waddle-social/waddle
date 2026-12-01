//! XEP-0334 §4: <store/> enables archival without changing headline routing.

#[path = "pending_delivery_ws_support/mod.rs"]
pub mod pending_delivery_ws_support;

use jid::Jid;
use pending_delivery_ws_support::{
    barrier_without_message, enable, presence, recv, send, PendingFixture,
};
use std::time::Duration;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::xep::xep0334::{add_hint, has_hint, Hint};
use xmpp_parsers::message::{Id, Lang, Message, MessageType};

async fn send_stored_headline(sender: &mut WsXmppClient, to: Jid, id: &str) {
    let mut message = Message::new(Some(to));
    message.type_ = MessageType::Headline;
    message.id = Some(Id(id.to_owned()));
    message.bodies.insert(Lang::new(), id.to_owned());
    add_hint(&mut message, Hint::Store);
    send(sender, message.into()).await;
}

async fn expect_headline(client: &mut WsXmppClient, id: &str) -> Message {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = recv(client).await;
            if !frame.is("message", xmpp_parsers::ns::JABBER_CLIENT) {
                continue;
            }
            let message = Message::try_from(frame).expect("typed routed message");
            // Ignore unrelated server notifications, but never discard a
            // tested headline: an incorrectly routed earlier stanza fails.
            if message
                .id
                .as_ref()
                .is_some_and(|id| id.0.starts_with("hint-headline-"))
            {
                assert_eq!(message.id.as_ref().map(|value| value.0.as_str()), Some(id));
                assert_eq!(message.type_, MessageType::Headline);
                assert!(has_hint(&message, Hint::Store));
                return message;
            }
        }
    })
    .await
    .expect("expected headline on the real WebSocket")
}

async fn archive_count(fixture: &PendingFixture) -> i64 {
    let db = fixture.storage.database();
    let guard = db.guard().await.expect("archive inspection database");
    let mut rows = guard
        .query(
            "SELECT COUNT(*) FROM mam_messages WHERE room_jid = ?",
            waddle_server::db_params![fixture.recipient.to_string()],
        )
        .await
        .expect("recipient archive count");
    rows.next()
        .await
        .expect("count row")
        .expect("archive count")
        .get(0)
        .expect("integer count")
}

async fn wait_for_terminal_messages(fixture: &PendingFixture, expected: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let db = fixture.storage.database();
            let guard = db.guard().await.expect("ingress inspection database");
            let mut rows = guard
                .query(
                    "SELECT COUNT(*) FROM ingress_messages WHERE terminal_at IS NOT NULL",
                    (),
                )
                .await
                .expect("settled ingress count");
            let count: i64 = rows
                .next()
                .await
                .expect("count row")
                .expect("count")
                .get(0)
                .expect("integer count");
            if count >= expected {
                return;
            }
            drop(rows);
            drop(guard);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("message routing effects settle");
}
