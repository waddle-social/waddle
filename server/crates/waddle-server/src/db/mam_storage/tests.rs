//! The MAM archive on a baseline-schema tenant database.

use chrono::{Duration, Utc};
use jid::BareJid;
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};
use waddle_xmpp::mam::{
    ArchivedTombstone, MamArchiveKind, MamQuery, MamStorage, StoreOutcome, TerminalTombstoneOutcome,
};
use waddle_xmpp_core::mam::{ArchiveOrdinal, ArchivedMessage};

use super::DatabaseMamStorage;
use crate::db::Database;

async fn storage(dir: &std::path::Path) -> DatabaseMamStorage {
    let template = dir.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("template");
    let path = dir.join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision");
    let db = TenantDb::open(
        &path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open");
    DatabaseMamStorage::from_baseline_database(Database::from_tenant_db("mam-test", db))
        .expect("baseline database")
}

fn archive() -> BareJid {
    "alice@example.com".parse().expect("archive")
}

fn message(id: &str, body: &str, from: &str, age_minutes: i64) -> ArchivedMessage {
    let archive = archive();
    ArchivedMessage {
        id: id.to_owned(),
        body: Some(body.to_owned()),
        timestamp: Utc::now() - Duration::minutes(age_minutes),
        ..ArchivedMessage::for_test(from.parse().expect("from"), archive.clone().into())
    }
}

async fn fill(storage: &DatabaseMamStorage) {
    for (index, id) in ["m1", "m2", "m3", "m4"].iter().enumerate() {
        let from = if index % 2 == 0 {
            "bob@example.com/phone"
        } else {
            "carol@example.com/laptop"
        };
        let stored = storage
            .store_message(
                &archive(),
                &message(id, &format!("body {id}"), from, 100 - index as i64 * 10),
            )
            .await
            .expect("store");
        assert!(matches!(stored, StoreOutcome::Stored { .. }));
    }
}

fn ids(result: &waddle_xmpp_core::mam::MamResult) -> Vec<&str> {
    result.messages.iter().map(|m| m.id.as_str()).collect()
}

#[tokio::test]
async fn a_non_baseline_database_is_refused() {
    let db = Database::in_memory("mam-sqlite").await.expect("db");
    assert!(DatabaseMamStorage::from_baseline_database(db).is_err());
}

#[tokio::test]
async fn store_allocates_ordinals_and_lookups_find_the_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = storage(dir.path()).await;
    let first = storage
        .store_message(&archive(), &message("m1", "one", "bob@example.com/p", 5))
        .await
        .expect("first");
    let second = storage
        .store_message(&archive(), &message("m2", "two", "bob@example.com/p", 4))
        .await
        .expect("second");
    let one = ArchiveOrdinal::from_storage(1).expect("one");
    assert_eq!(
        first,
        StoreOutcome::Stored {
            stanza_id: "m1".into(),
            ordinal: one
        }
    );
    assert_eq!(
        second,
        StoreOutcome::Stored {
            stanza_id: "m2".into(),
            ordinal: one.next().expect("two")
        }
    );
    assert_eq!(storage.count_messages(&archive()).await.expect("count"), 2);
    let found = storage
        .get_message("m2")
        .await
        .expect("get")
        .expect("present");
    assert_eq!(found.body.as_deref(), Some("two"));
    assert!(storage.get_message("nope").await.expect("get").is_none());
    assert!(storage
        .get_message_by_archive_or_stanza_id(&archive(), "m1")
        .await
        .expect("lookup")
        .is_some());
}

#[tokio::test]
async fn rsm_paging_and_filters_select_the_right_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = storage(dir.path()).await;
    fill(&storage).await;

    let all = storage
        .query_messages(&archive(), MamArchiveKind::Personal, &MamQuery::default())
        .await
        .expect("all");
    assert_eq!(ids(&all), ["m1", "m2", "m3", "m4"]);
    assert_eq!(all.count, Some(4));
    assert!(all.complete);

    let page = storage
        .query_messages(
            &archive(),
            MamArchiveKind::Personal,
            &MamQuery {
                max: Some(2),
                ..MamQuery::default()
            },
        )
        .await
        .expect("page");
    assert_eq!(ids(&page), ["m1", "m2"]);
    assert!(!page.complete);

    let after = storage
        .query_messages(
            &archive(),
            MamArchiveKind::Personal,
            &MamQuery {
                after_id: Some("m2".into()),
                ..MamQuery::default()
            },
        )
        .await
        .expect("after");
    assert_eq!(ids(&after), ["m3", "m4"]);

    let last = storage
        .query_messages(
            &archive(),
            MamArchiveKind::Personal,
            &MamQuery {
                max: Some(2),
                before_id: Some(String::new()),
                ..MamQuery::default()
            },
        )
        .await
        .expect("last page");
    assert_eq!(ids(&last), ["m3", "m4"]);

    let with_bob = storage
        .query_messages(
            &archive(),
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some("bob@example.com".parse().expect("with")),
                ..MamQuery::default()
            },
        )
        .await
        .expect("with");
    assert_eq!(ids(&with_bob), ["m1", "m3"]);

    let recent = storage
        .query_messages(
            &archive(),
            MamArchiveKind::Personal,
            &MamQuery {
                start: Some(Utc::now() - Duration::minutes(95)),
                ..MamQuery::default()
            },
        )
        .await
        .expect("time filter");
    assert_eq!(ids(&recent), ["m2", "m3", "m4"]);
}

#[tokio::test]
async fn archive_bounds_report_the_first_and_last_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = storage(dir.path()).await;
    assert!(storage
        .archive_bounds(&archive(), MamArchiveKind::Personal, None)
        .await
        .expect("empty")
        .is_none());
    fill(&storage).await;
    let bounds = storage
        .archive_bounds(&archive(), MamArchiveKind::Personal, None)
        .await
        .expect("bounds")
        .expect("some");
    assert_eq!(bounds.start.id, "m1");
    assert_eq!(bounds.end.id, "m4");
}

fn tombstone() -> ArchivedTombstone {
    ArchivedTombstone {
        retraction_id: None,
        stamp: Utc::now(),
        moderation: None,
        reason: None,
        replaces_id: None,
        sender_scope: None,
    }
}

#[tokio::test]
async fn a_tombstone_replaces_the_body_and_a_second_terminal_one_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = storage(dir.path()).await;
    fill(&storage).await;
    assert!(storage
        .replace_with_tombstone("m2", tombstone())
        .await
        .expect("tombstone"));
    let row = storage
        .get_message("m2")
        .await
        .expect("get")
        .expect("present");
    assert!(row.body.is_none(), "the body is wiped");
    assert!(!storage
        .replace_with_tombstone("missing", tombstone())
        .await
        .expect("missing"));
    assert_eq!(
        storage
            .replace_with_terminal_tombstone("missing", tombstone())
            .await
            .expect("terminal missing"),
        TerminalTombstoneOutcome::NotFound
    );
}

#[tokio::test]
async fn archives_are_independent_counters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = storage(dir.path()).await;
    let other: BareJid = "bob@example.com".parse().expect("other");
    storage
        .store_message(&archive(), &message("a1", "x", "bob@example.com/p", 3))
        .await
        .expect("a");
    let in_other = storage
        .store_message(
            &other,
            &ArchivedMessage {
                id: "b1".into(),
                ..ArchivedMessage::for_test(
                    "alice@example.com/p".parse().expect("from"),
                    other.clone().into(),
                )
            },
        )
        .await
        .expect("b");
    assert_eq!(
        in_other,
        StoreOutcome::Stored {
            stanza_id: "b1".into(),
            ordinal: ArchiveOrdinal::from_storage(1).expect("one")
        }
    );
}
