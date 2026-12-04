use chrono::{DateTime, Utc};
use jid::BareJid;
use waddle_tenancy::tenant_db::{TenantTxHandle, TxMode};
use waddle_tenancy::TenantValue;
use waddle_xmpp_core::mam::{ArchivedMessage, ArchivedRichMessage};
use waddle_xmpp_core::xep0359::StanzaId;

use super::executor_ops;
use super::TenantMamStorage;
use crate::mam::storage::{MamStorage, MamStorageError};

struct Fixture<'a> {
    id: &'a str,
    archive: &'a BareJid,
    timestamp: &'a str,
    body: Option<&'a str>,
    stanza_id: Option<&'a str>,
    origin_id: Option<&'a str>,
    rich: Option<&'a str>,
    thread: Option<&'a str>,
    parent: Option<&'a str>,
    reply_id: Option<&'a str>,
    reply_jid: Option<&'a str>,
    nickname_generation: Option<i64>,
    ordinal: i64,
}

impl<'a> Fixture<'a> {
    fn new(id: &'a str, archive: &'a BareJid, ordinal: i64) -> Self {
        Self {
            id,
            archive,
            timestamp: "2024-02-01T12:00:00Z",
            body: None,
            stanza_id: None,
            origin_id: None,
            rich: None,
            thread: None,
            parent: None,
            reply_id: None,
            reply_jid: None,
            nickname_generation: None,
            ordinal,
        }
    }
}

struct Harness<'a>(&'a mut TenantTxHandle);

impl Harness<'_> {
    async fn insert(&mut self, row: Fixture<'_>) {
        let text = |value: Option<&str>| value.map_or(TenantValue::Null, TenantValue::from);
        self.0
            .execute(
                "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, origin_id, message_type, rich_payload, thread_id, parent_thread_id, reply_to_id, reply_to_jid, nickname_generation, archive_seq) VALUES (?, ?, ?, 'alice@example.com/device', ?, ?, ?, ?, 'chat', ?, ?, ?, ?, ?, ?, ?)",
                vec![
                    TenantValue::from(row.id),
                    TenantValue::from(row.archive.as_str()),
                    TenantValue::from(row.timestamp),
                    TenantValue::from(row.archive.as_str()),
                    text(row.body),
                    text(row.stanza_id),
                    text(row.origin_id),
                    text(row.rich),
                    text(row.thread),
                    text(row.parent),
                    text(row.reply_id),
                    text(row.reply_jid),
                    row.nickname_generation.map_or(TenantValue::Null, TenantValue::from),
                    TenantValue::from(row.ordinal),
                ],
            )
            .await
            .expect("insert fixture");
    }

    async fn lookup(&mut self, id: &StanzaId) -> Result<Option<ArchivedMessage>, MamStorageError> {
        executor_ops::get_message_by_archive_or_stanza_id(self.0, &id.by.to_bare(), id.as_str())
            .await
    }
}

async fn lookup_contract(harness: &mut Harness<'_>) {
    let archive: BareJid = "lookup@rooms.example".parse().expect("archive");
    let other: BareJid = "other@rooms.example".parse().expect("other archive");
    let identity = |name: &str| StanzaId::new(name, archive.clone().into());

    let mut first = Fixture::new("shared", &archive, 1);
    first.stanza_id = Some("old-wire");
    first.body = Some("first");
    harness.insert(first).await;

    let mut rich = ArchivedRichMessage::default();
    rich.subjects.insert("en".into(), "topic".into());
    let rich_json = serde_json::to_string(&rich).expect("encode rich fixture");
    let mut newer = Fixture::new("newer", &archive, 2);
    newer.timestamp = "2020-01-01T00:00:00Z";
    newer.body = Some("");
    newer.stanza_id = Some("shared");
    newer.origin_id = Some("origin-only");
    newer.rich = Some(&rich_json);
    newer.thread = Some("thread");
    newer.parent = Some("parent");
    newer.reply_id = Some("reply");
    newer.reply_jid = Some("bob@example.com");
    newer.nickname_generation = Some(7);
    harness.insert(newer).await;

    harness
        .insert(Fixture::new("null-fields", &archive, 3))
        .await;
    let mut broken = Fixture::new("malformed", &archive, 4);
    broken.parent = Some("orphan");
    harness.insert(broken).await;
    let mut invalid_ordinal = Fixture::new("invalid-ordinal", &archive, 0);
    invalid_ordinal.body = Some("bad sequence");
    harness.insert(invalid_ordinal).await;

    // This later ordinal in a different archive must never win the collision.
    let mut collision = Fixture::new("other-row", &other, 99);
    collision.stanza_id = Some("shared");
    harness.insert(collision).await;

    let got = harness
        .lookup(&identity("shared"))
        .await
        .expect("lookup collision")
        .expect("matching row");
    assert_eq!(got.id, "newer");
    assert_eq!(got.ordinal.expect("ordinal").to_storage(), 2);
    assert_eq!(
        got.timestamp,
        DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc)
    );
    assert_eq!(got.body.as_deref(), Some(""));
    assert_eq!(got.rich, Some(rich));
    assert_eq!(got.nickname_generation, Some(7));
    let thread = got.thread.expect("thread");
    assert_eq!(thread.id.as_str(), "thread");
    assert_eq!(thread.parent.expect("parent").as_str(), "parent");
    let reply = got.reply.expect("reply");
    assert_eq!(reply.id.as_str(), "reply");
    assert_eq!(reply.to.expect("reply to").to_string(), "bob@example.com");
    assert_eq!(got.stanza_id.expect("wire id"), identity("shared"));
    assert_eq!(got.origin_id.expect("origin").as_str(), "origin-only");

    let from_full_jid = StanzaId::new(
        "newer",
        "lookup@rooms.example/device".parse().expect("full JID"),
    );
    assert_eq!(
        harness
            .lookup(&from_full_jid)
            .await
            .expect("lookup by id")
            .expect("id row")
            .id,
        "newer"
    );
    assert_eq!(
        harness
            .lookup(&identity("old-wire"))
            .await
            .expect("old wire")
            .expect("old row")
            .id,
        "shared"
    );
    let null = harness
        .lookup(&identity("null-fields"))
        .await
        .expect("nullable row")
        .expect("present");
    assert_eq!(null.body, None);
    assert_eq!(null.rich, None);
    assert_eq!(null.stanza_id, None);
    assert_eq!(null.thread, None);
    assert_eq!(null.reply, None);
    assert_eq!(null.nickname_generation, None);
    assert!(harness
        .lookup(&identity("origin-only"))
        .await
        .expect("origin miss")
        .is_none());
    assert!(harness
        .lookup(&StanzaId::new("newer", other.clone().into()))
        .await
        .expect("wrong archive miss")
        .is_none());
    assert!(matches!(
        harness.lookup(&identity("malformed")).await,
        Err(MamStorageError::Serialization(_))
    ));
    assert!(matches!(
        harness.lookup(&identity("invalid-ordinal")).await,
        Err(MamStorageError::InvalidOrdinal(_))
    ));
}

#[tokio::test]
async fn lookup_runs_on_the_callers_transaction_and_preserves_decode_contract() {
    let storage = TenantMamStorage::open_for_test().await.expect("schema");
    let mut tx = storage
        .tenant_db()
        .begin(TxMode::Write)
        .await
        .expect("transaction");
    lookup_contract(&mut Harness(&mut tx)).await;
    tx.rollback().await.expect("rollback");
    let archive: BareJid = "lookup@rooms.example".parse().expect("archive");
    assert!(storage
        .get_message_by_archive_or_stanza_id(&archive, "shared")
        .await
        .expect("lookup after rollback")
        .is_none());
}
