//! Storage schema creation, migration, and round-trip tests for the notification outbox.
//!
//! Extracted from the former inline `mod tests` in `src/notification_outbox.rs`.

use crate::notification_outbox::support::{bare, db_query};
use jid::Jid;
use waddle_server::db::Database;
use waddle_server::notification_outbox::{
    NotificationCandidate, NotificationCandidateInsertOutcome, NotificationClass,
    NotificationOutboxStore, NotificationReason,
};
use waddle_xmpp_core::xep0359::StanzaId;

/// Round-trip regression for the new `DirectMessageMention` class /
/// `OfflineDirectMessageMention` reason variants introduced in
/// slice 1 of #526. Inserts a DM candidate with `is_mention=true`
/// and asserts the persisted row carries the typed `dm_mention`
/// class and `offline_dm_mention` reason values.
#[tokio::test]
async fn direct_message_mention_class_round_trips_through_storage() {
    let db = Database::in_memory("notification-outbox-dm-mention-roundtrip")
        .await
        .unwrap();
    let store = NotificationOutboxStore::try_new(db.clone())
        .await
        .expect("store init");
    let recipient = bare("bob@example.com");
    let plain = NotificationCandidate::direct_message(
        recipient.clone(),
        "alice@example.com/web".parse().expect("full sender jid"),
        StanzaId::new("plain-dm", Jid::from(recipient.clone())),
        false,
    )
    .expect("plain dm candidate");
    let mention = NotificationCandidate::direct_message(
        recipient.clone(),
        "alice@example.com/web".parse().expect("full sender jid"),
        StanzaId::new("mention-dm", Jid::from(recipient.clone())),
        true,
    )
    .expect("dm_mention candidate");
    assert_eq!(plain.class(), NotificationClass::DirectMessage);
    assert_eq!(plain.reason(), NotificationReason::OfflineDirectMessage);
    assert_eq!(mention.class(), NotificationClass::DirectMessageMention);
    assert_eq!(
        mention.reason(),
        NotificationReason::OfflineDirectMessageMention
    );
    assert_eq!(
        store.insert_candidate(&plain).await.expect("insert plain"),
        NotificationCandidateInsertOutcome::Inserted
    );
    assert_eq!(
        store
            .insert_candidate(&mention)
            .await
            .expect("insert mention"),
        NotificationCandidateInsertOutcome::Inserted
    );
    let mut rows = db_query(
        &db,
        "SELECT class, reason FROM notification_candidates ORDER BY stanza_id",
        (),
    )
    .await
    .expect("query round-trip candidates");
    let mention_row = rows
        .next()
        .await
        .expect("first row query")
        .expect("mention row");
    let plain_row = rows
        .next()
        .await
        .expect("second row query")
        .expect("plain row");
    assert_eq!(
        mention_row.get::<String>(0).expect("mention class"),
        "dm_mention"
    );
    assert_eq!(
        mention_row.get::<String>(1).expect("mention reason"),
        "offline_dm_mention"
    );
    assert_eq!(plain_row.get::<String>(0).expect("plain class"), "dm");
    assert_eq!(
        plain_row.get::<String>(1).expect("plain reason"),
        "offline_dm"
    );
}
