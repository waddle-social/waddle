use super::{
    InMemoryMamStorage, MamArchiveKind, MamStorage, MamStorageError, StoreOutcome, TenantMamStorage,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use jid::{BareJid, Jid};
use std::path::{Path, PathBuf};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_tenancy::{build_template, provision_from_template, TenantDb, TenantDbOptions};
use waddle_xmpp_core::mam::{ArchivedMessage, MamFilterStanzaId, MamQuery, MamResult};

fn filter_id(s: &str) -> MamFilterStanzaId {
    MamFilterStanzaId::try_new(s).expect("valid test fixture id")
}

async fn create_test_storage() -> TenantMamStorage {
    TenantMamStorage::open_for_test().await.unwrap()
}

/// Provision a tenant database file from the baseline schema in `dir`.
async fn provision_tenant_file(dir: &Path) -> PathBuf {
    let template = dir.join("template.db");
    build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("template");
    let path = dir.join("tenant.db");
    provision_from_template(&template, &path)
        .await
        .expect("provision");
    path
}

/// Open the archive stored in the tenant database file at `path`.
async fn open_tenant_file(path: &Path) -> TenantMamStorage {
    let db = TenantDb::open(
        path,
        TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
    )
    .await
    .expect("open tenant file");
    TenantMamStorage::from_tenant_db(db)
}

/// Close the database so the file can be reopened by a new owner.
async fn close_archive(storage: TenantMamStorage) {
    storage
        .tenant_db()
        .clone()
        .close()
        .await
        .expect("close tenant database");
}

fn jid(value: &str) -> Jid {
    value.parse::<Jid>().expect("valid jid literal")
}

fn bare(value: &str) -> BareJid {
    value.parse::<BareJid>().expect("valid bare jid literal")
}

fn user_device() -> Jid {
    jid("user@example.com/device")
}

fn archive_alice(archive: &BareJid) -> Jid {
    format!("{archive}/alice")
        .parse::<Jid>()
        .expect("valid jid")
}

fn expect_stored(outcome: StoreOutcome) -> String {
    match outcome {
        StoreOutcome::Stored { stanza_id, .. } => stanza_id,
        other => panic!("expected a newly stored row, got {other:?}"),
    }
}

fn muc_rich(real_jid: &str) -> waddle_xmpp_core::mam::ArchivedRichMessage {
    use waddle_xmpp_core::mam::{ArchivedMucSender, ArchivedRichMessage};
    use waddle_xmpp_core::types::{Affiliation, Role};

    ArchivedRichMessage {
        muc_sender: Some(ArchivedMucSender {
            jid: jid(real_jid),
            affiliation: Affiliation::Member,
            role: Role::Participant,
        }),
        ..ArchivedRichMessage::default()
    }
}

async fn assert_sender_origin_lookup_precedence_and_room_scope(storage: &dyn MamStorage) {
    use waddle_xmpp_core::xep0359::{OriginId, StanzaId};

    let personal_archive = bare("alice@example.com");
    let collision = OriginId::new("collision-id");
    let base = DateTime::parse_from_rfc3339("2026-07-01T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);
    storage
        .store_message(
            &personal_archive,
            &ArchivedMessage {
                id: "legacy-wire-collision".to_string(),
                timestamp: base,
                stanza_id: Some(StanzaId::new(
                    collision.as_str(),
                    Jid::from(personal_archive.clone()),
                )),
                ..ArchivedMessage::for_test(
                    jid("alice@example.com/phone"),
                    jid("bob@example.com/laptop"),
                )
            },
        )
        .await
        .expect("store wire-id collision");
    storage
        .store_message(
            &personal_archive,
            &ArchivedMessage {
                id: "explicit-origin-target".to_string(),
                timestamp: base + ChronoDuration::seconds(1),
                origin_id: Some(collision.clone()),
                stanza_id: Some(StanzaId::new(
                    "explicit-wire-id",
                    Jid::from(personal_archive.clone()),
                )),
                ..ArchivedMessage::for_test(
                    jid("alice@example.com/tablet"),
                    jid("bob@example.com/laptop"),
                )
            },
        )
        .await
        .expect("store explicit origin target");

    let personal = storage
        .get_message_by_sender_and_origin_id(
            &personal_archive,
            MamArchiveKind::Personal,
            &jid("alice@example.com"),
            &collision,
        )
        .await
        .expect("personal lookup")
        .expect("personal target");
    assert_eq!(personal.id, "explicit-origin-target");

    let room = bare("room@conference.example");
    for (id, sender) in [
        ("alice-room-message", "room@conference.example/alice"),
        ("bob-room-message", "room@conference.example/bob"),
    ] {
        storage
            .store_message(
                &room,
                &ArchivedMessage {
                    id: id.to_string(),
                    origin_id: Some(OriginId::new("shared-room-origin")),
                    ..ArchivedMessage::for_test(jid(sender), jid("room@conference.example"))
                },
            )
            .await
            .expect("store room occupant row");
    }
    let room_target = storage
        .get_message_by_sender_and_origin_id(
            &room,
            MamArchiveKind::Room,
            &jid("room@conference.example/alice"),
            &OriginId::new("shared-room-origin"),
        )
        .await
        .expect("room lookup")
        .expect("room target");
    assert_eq!(room_target.id, "alice-room-message");
}

#[tokio::test]
async fn inmemory_sender_origin_lookup_prefers_origin_and_scopes_room_occupants() {
    assert_sender_origin_lookup_precedence_and_room_scope(&InMemoryMamStorage::new()).await;
}

#[tokio::test]
async fn sqlite_sender_origin_lookup_prefers_origin_and_scopes_room_occupants() {
    assert_sender_origin_lookup_precedence_and_room_scope(&create_test_storage().await).await;
}

#[tokio::test]
async fn test_store_and_retrieve_message() {
    let storage = create_test_storage().await;

    let archive = bare("room@conference.example.com");
    let msg = ArchivedMessage {
        body: Some("Hello, world!".to_string()),
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            "abc123",
            jid(&archive.to_string()),
        )),
        ..ArchivedMessage::for_test(
            jid("user@example.com/nick"),
            jid("room@conference.example.com"),
        )
    };

    let archive_id = expect_stored(storage.store_message(&archive, &msg).await.unwrap());
    assert!(!archive_id.is_empty());

    let retrieved = storage.get_message(&archive_id).await.unwrap();
    assert!(retrieved.is_some());

    let retrieved = retrieved.unwrap();
    assert_eq!(retrieved.id, archive_id);
    assert_eq!(retrieved.body.as_deref(), Some("Hello, world!"));
    let sid = retrieved.stanza_id.expect("stanza_id round-trips");
    assert_eq!(sid.id, "abc123");
    assert_eq!(sid.by, jid(&archive.to_string()));
}

#[tokio::test]
async fn test_sqlite_groupchat_origin_retry_honors_tombstones() {
    let storage = create_test_storage().await;
    assert_groupchat_origin_retry_honors_tombstones(&storage).await;
}

#[tokio::test]
async fn test_inmemory_groupchat_origin_retry_honors_tombstones() {
    let storage = InMemoryMamStorage::new();
    assert_groupchat_origin_retry_honors_tombstones(&storage).await;
}

async fn assert_groupchat_origin_retry_honors_tombstones(storage: &dyn MamStorage) {
    use waddle_xmpp_core::mam::ArchivedTombstone;
    use waddle_xmpp_core::xep0359::OriginId;

    fn message(id: &str, origin_id: &str, body: &str, generation: u64) -> ArchivedMessage {
        ArchivedMessage {
            id: id.to_string(),
            body: Some(body.to_string()),
            origin_id: Some(OriginId::new(origin_id)),
            message_type: xmpp_parsers::message::MessageType::Groupchat,
            nickname_generation: Some(generation),
            rich: Some(muc_rich("alice@example.com/session")),
            ..ArchivedMessage::for_test(
                jid("room@conference.example.com/alice"),
                jid("room@conference.example.com"),
            )
        }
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

    let archive = bare("room@conference.example.com");
    let original = message("tombstone-original", "tombstone-origin", "secret", 1);
    assert_eq!(
        storage.store_message(&archive, &original).await.unwrap(),
        StoreOutcome::Stored {
            stanza_id: "tombstone-original".to_string(),
            ordinal: waddle_xmpp_core::mam::ArchiveOrdinal::from_storage(1).unwrap()
        }
    );
    assert!(storage
        .replace_with_tombstone("tombstone-original", tombstone())
        .await
        .unwrap());

    let retry = message("tombstone-retry", "tombstone-origin", "secret", 2);
    assert_eq!(
        storage.store_message(&archive, &retry).await.unwrap(),
        StoreOutcome::TombstoneHit("tombstone-original".to_string())
    );
    assert_eq!(storage.count_messages(&archive).await.unwrap(), 1);

    // Construct the pathological ordering before retracting the older row:
    // the tombstone must survive even when a live row shares its origin-id.
    let old = message("ordering-old", "ordering-origin", "old content", 3);
    let live = message("ordering-live", "ordering-origin", "live content", 4);
    assert_eq!(
        storage.store_message(&archive, &old).await.unwrap(),
        StoreOutcome::Stored {
            stanza_id: "ordering-old".to_string(),
            ordinal: waddle_xmpp_core::mam::ArchiveOrdinal::from_storage(2).unwrap()
        }
    );
    assert_eq!(
        storage.store_message(&archive, &live).await.unwrap(),
        StoreOutcome::Stored {
            stanza_id: "ordering-live".to_string(),
            ordinal: waddle_xmpp_core::mam::ArchiveOrdinal::from_storage(3).unwrap()
        }
    );
    assert!(storage
        .replace_with_tombstone("ordering-old", tombstone())
        .await
        .unwrap());
    let live_retry = message("ordering-retry", "ordering-origin", "live content", 5);
    assert_eq!(
        storage.store_message(&archive, &live_retry).await.unwrap(),
        StoreOutcome::TombstoneHit("ordering-old".to_string())
    );
    assert_eq!(storage.count_messages(&archive).await.unwrap(), 3);

    // A tombstone that retained the internal `sender_scope` swallows only
    // retries from the SAME real bare JID; a different account reusing the
    // nick + origin-id archives distinctly (Codex review on PR #1412).
    let scoped_original = message("scoped-original", "scoped-origin", "scoped secret", 6);
    assert_eq!(
        storage
            .store_message(&archive, &scoped_original)
            .await
            .unwrap(),
        StoreOutcome::Stored {
            stanza_id: "scoped-original".to_string(),
            ordinal: waddle_xmpp_core::mam::ArchiveOrdinal::from_storage(4).unwrap()
        }
    );
    let scoped_tombstone = ArchivedTombstone {
        reason: None,
        replaces_id: None,
        sender_scope: Some("alice@example.com".parse().expect("valid bare JID")),
        ..tombstone()
    };
    assert_eq!(
        storage
            .replace_with_terminal_tombstone("scoped-original", scoped_tombstone)
            .await
            .unwrap(),
        crate::mam::storage::TerminalTombstoneOutcome::Replaced
    );
    let same_user_retry = message("scoped-retry", "scoped-origin", "scoped secret", 7);
    assert_eq!(
        storage
            .store_message(&archive, &same_user_retry)
            .await
            .unwrap(),
        StoreOutcome::TombstoneHit("scoped-original".to_string())
    );
    let mut different_user = message("scoped-other", "scoped-origin", "fresh content", 1);
    different_user.rich = Some(muc_rich("mallory@example.com/session"));
    assert_eq!(
        storage
            .store_message(&archive, &different_user)
            .await
            .unwrap(),
        StoreOutcome::Stored {
            stanza_id: "scoped-other".to_string(),
            ordinal: waddle_xmpp_core::mam::ArchiveOrdinal::from_storage(5).unwrap()
        }
    );
}

#[tokio::test]
async fn test_store_and_retrieve_reply_thread_metadata() {
    let storage = create_test_storage().await;

    let msg = ArchivedMessage {
            body: Some("Reply body".to_string()),
            stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
                "archive-stanza-1",
                jid("room@conference.example.com"),
            )),
            thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::root(
                waddle_xmpp_core::mam::ThreadId::try_new("thread-root-1").expect("thread id"),
            )),
            reply: Some(waddle_xmpp_core::mam::ArchivedReply {
                id: waddle_xmpp_core::mam::RichMessageId::try_new("parent-message-1")
                    .expect("non-empty reply id"),
                to: Some(jid("bob@example.com")),
            }),
            origin_id: Some(waddle_xmpp_core::xep0359::OriginId::new("origin-abc")),
            message_type: xmpp_parsers::message::MessageType::Groupchat,
            stanza_xml: Some(
                "<message xmlns='jabber:client' from='room@conference.example.com/alice' to='room@conference.example.com' type='groupchat' id='archive-stanza-1'><body>Reply body</body></message>".to_string(),
            ),
            ..ArchivedMessage::for_test(
                jid("room@conference.example.com/alice"),
                jid("room@conference.example.com"),
            )
        };

    let archive_id = expect_stored(
        storage
            .store_message(&bare("room@conference.example.com"), &msg)
            .await
            .unwrap(),
    );

    let retrieved = storage
        .get_message(&archive_id)
        .await
        .unwrap()
        .expect("archived message");

    assert_eq!(
        retrieved.thread.as_ref().map(|t| t.id.as_str()),
        Some("thread-root-1")
    );
    let reply = retrieved.reply.as_ref().expect("reply present");
    assert_eq!(reply.id.as_str(), "parent-message-1");
    assert_eq!(
        reply.to.as_ref().map(|jid| jid.to_string()),
        Some("bob@example.com".to_string())
    );
    assert_eq!(
        retrieved.origin_id.as_ref().map(|o| o.id.as_str()),
        Some("origin-abc")
    );
    assert_eq!(
        retrieved.message_type,
        xmpp_parsers::message::MessageType::Groupchat
    );
    assert!(retrieved.stanza_xml.is_some());
}

#[tokio::test]
async fn xep_0201_parent_thread_id_round_trips_through_storage() {
    // Locks the column-level round-trip for the new parent_thread_id
    // column. Replay of `<thread parent>` is covered separately by the
    // mam.rs replay-builder tests in commit 4.
    let storage = create_test_storage().await;
    let msg = ArchivedMessage {
        body: Some("Nested-thread reply".to_string()),
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            "archive-stanza-2",
            jid("room@conference.example.com"),
        )),
        thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::child(
            waddle_xmpp_core::mam::ThreadId::try_new("child-thread").expect("thread id"),
            waddle_xmpp_core::mam::ThreadId::try_new("root-thread").expect("parent id"),
        )),
        message_type: xmpp_parsers::message::MessageType::Groupchat,
        ..ArchivedMessage::for_test(
            jid("room@conference.example.com/alice"),
            jid("room@conference.example.com"),
        )
    };

    let archive_id = expect_stored(
        storage
            .store_message(&bare("room@conference.example.com"), &msg)
            .await
            .unwrap(),
    );

    let retrieved = storage
        .get_message(&archive_id)
        .await
        .unwrap()
        .expect("archived message");

    let thread = retrieved.thread.as_ref().expect("thread present");
    assert_eq!(thread.id.as_str(), "child-thread");
    assert_eq!(
        thread.parent.as_ref().map(|t| t.as_str()),
        Some("root-thread")
    );
}

#[tokio::test]
async fn test_query_with_pagination() {
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");

    for body in ["one", "two", "three"] {
        let msg = ArchivedMessage {
            body: Some(body.to_string()),
            ..ArchivedMessage::for_test(user_device(), archive_jid.clone())
        };
        storage.store_message(&archive, &msg).await.unwrap();
    }

    let page_one = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page_one.messages.len(), 2);
    assert!(!page_one.complete);

    let page_two = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                after_id: page_one.last_id.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page_two.messages.len(), 1);
    assert_eq!(page_two.messages[0].body.as_deref(), Some("three"));
}

#[tokio::test]
async fn sqlite_full_occupant_with_excludes_siblings_before_pagination() {
    let storage = create_test_storage().await;
    assert_full_occupant_with_excludes_siblings_before_pagination(&storage).await;
}

#[tokio::test]
async fn inmemory_full_occupant_with_excludes_siblings_before_pagination() {
    let storage = InMemoryMamStorage::new();
    assert_full_occupant_with_excludes_siblings_before_pagination(&storage).await;
}

async fn assert_full_occupant_with_excludes_siblings_before_pagination(storage: &dyn MamStorage) {
    let archive = bare("user@example.com");
    let owner_account = jid("user@example.com");
    let alice_occupant = jid("room@conference.example.com/alice");
    let bob_occupant = jid("room@conference.example.com/bob");
    let base = DateTime::parse_from_rfc3339("2026-07-01T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);

    for (id, seconds, from, to, body) in [
        (
            "alice-incoming",
            0,
            alice_occupant.clone(),
            owner_account.clone(),
            "alice incoming",
        ),
        (
            "bob-incoming",
            1,
            bob_occupant.clone(),
            owner_account.clone(),
            "bob incoming",
        ),
        (
            "alice-outgoing",
            2,
            owner_account.clone(),
            alice_occupant.clone(),
            "alice outgoing",
        ),
        (
            "bob-outgoing",
            3,
            owner_account.clone(),
            bob_occupant.clone(),
            "bob outgoing",
        ),
        (
            "alice-later",
            4,
            alice_occupant.clone(),
            owner_account.clone(),
            "alice later",
        ),
    ] {
        storage
            .store_message(
                &archive,
                &ArchivedMessage {
                    id: id.to_string(),
                    timestamp: base + ChronoDuration::seconds(seconds),
                    body: Some(body.to_string()),
                    ..ArchivedMessage::for_test(from, to)
                },
            )
            .await
            .expect("store interleaved MUC PM");
    }

    let first = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(alice_occupant.clone()),
                max: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("query alice first page");
    assert_eq!(bodies(&first), vec!["alice incoming", "alice outgoing"]);
    assert_eq!(first.count, Some(3));
    assert!(!first.complete);

    let second = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(alice_occupant),
                after_id: first.last_id.clone(),
                max: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("query alice second page");
    assert_eq!(bodies(&second), vec!["alice later"]);
    assert_eq!(second.count, Some(3));
    assert!(second.complete);
}

#[tokio::test]
async fn sqlite_owner_with_returns_only_self_chat_rows() {
    let storage = create_test_storage().await;
    assert_owner_with_returns_only_self_chat_rows(&storage).await;
}

#[tokio::test]
async fn inmemory_owner_with_returns_only_self_chat_rows() {
    let storage = InMemoryMamStorage::new();
    assert_owner_with_returns_only_self_chat_rows(&storage).await;
}

async fn assert_owner_with_returns_only_self_chat_rows(storage: &dyn MamStorage) {
    let archive = bare("juliet@example.com");
    let owner = jid("juliet@example.com");
    let base = DateTime::parse_from_rfc3339("2026-07-01T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);

    for (id, seconds, from, to) in [
        (
            "self-chat-one",
            0,
            jid("juliet@example.com/balcony"),
            jid("juliet@example.com/chamber"),
        ),
        (
            "ordinary-outgoing",
            1,
            jid("juliet@example.com/phone"),
            jid("romeo@example.com/mobile"),
        ),
        (
            "ordinary-incoming",
            2,
            jid("romeo@example.com/desktop"),
            jid("juliet@example.com/tablet"),
        ),
        ("self-chat-two", 3, jid("juliet@example.com/balcony"), owner),
        (
            "unrelated",
            4,
            jid("mercutio@example.com/phone"),
            jid("benvolio@example.com/tablet"),
        ),
    ] {
        storage
            .store_message(
                &archive,
                &ArchivedMessage {
                    id: id.to_string(),
                    timestamp: base + ChronoDuration::seconds(seconds),
                    body: Some(id.to_string()),
                    ..ArchivedMessage::for_test(from, to)
                },
            )
            .await
            .expect("store archive fixture");
    }

    let bare_owner = storage
        .query_messages(
            &archive,
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some(jid("juliet@example.com")),
                ..Default::default()
            },
        )
        .await
        .expect("query self-chat archive");

    let ids = bare_owner
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["self-chat-one", "self-chat-two"]);
    assert_eq!(bare_owner.count, Some(2));

    let full_owner_resource = storage
        .query_messages(
            &archive,
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some(jid("juliet@example.com/query-device")),
                ..Default::default()
            },
        )
        .await
        .expect("query exact full owner resource");
    assert!(full_owner_resource.messages.is_empty());
    assert_eq!(full_owner_resource.count, Some(0));
    assert!(full_owner_resource.complete);

    let ordinary_bare = storage
        .query_messages(
            &archive,
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some(jid("romeo@example.com")),
                ..Default::default()
            },
        )
        .await
        .expect("query ordinary contact by bare JID");
    let ordinary_ids = ordinary_bare
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ordinary_ids, vec!["ordinary-outgoing", "ordinary-incoming"]);
    assert_eq!(ordinary_bare.count, Some(2));

    let ordinary_full = storage
        .query_messages(
            &archive,
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some(jid("romeo@example.com/desktop")),
                ..Default::default()
            },
        )
        .await
        .expect("query ordinary contact by full JID");
    assert_eq!(ordinary_full.messages[0].id, "ordinary-incoming");
    assert_eq!(ordinary_full.messages.len(), 1);
    assert_eq!(ordinary_full.count, Some(1));

    let empty = storage
        .query_messages(
            &archive,
            MamArchiveKind::Personal,
            &MamQuery {
                with: Some(jid("tybalt@example.com")),
                ..Default::default()
            },
        )
        .await
        .expect("query contact absent from archive");
    assert!(empty.messages.is_empty());
    assert_eq!(empty.count, Some(0));
    assert!(empty.complete);
}

#[tokio::test]
async fn sqlite_room_archive_full_occupant_with_is_exact() {
    let storage = create_test_storage().await;
    assert_room_archive_full_occupant_with_is_exact(&storage).await;
}

#[tokio::test]
async fn inmemory_room_archive_full_occupant_with_is_exact() {
    let storage = InMemoryMamStorage::new();
    assert_room_archive_full_occupant_with_is_exact(&storage).await;
}

async fn assert_room_archive_full_occupant_with_is_exact(storage: &dyn MamStorage) {
    let room = bare("room@example.com");
    let room_jid = jid("room@example.com");
    let alice = jid("room@example.com/alice");
    let bob = jid("room@example.com/bob");
    let base = DateTime::parse_from_rfc3339("2026-07-02T12:00:00Z")
        .expect("valid timestamp")
        .with_timezone(&Utc);

    for (id, seconds, from) in [
        ("alice-one", 0, alice.clone()),
        ("bob-one", 1, bob),
        ("alice-two", 2, alice.clone()),
    ] {
        storage
            .store_message(
                &room,
                &ArchivedMessage {
                    id: id.to_string(),
                    timestamp: base + ChronoDuration::seconds(seconds),
                    ..ArchivedMessage::for_test(from, room_jid.clone())
                },
            )
            .await
            .expect("store room archive fixture");
    }

    let first = storage
        .query_messages(
            &room,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(alice.clone()),
                max: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("query first Alice page");
    assert_eq!(first.messages[0].id, "alice-one");
    assert_eq!(first.count, Some(2));
    assert!(!first.complete);

    let second = storage
        .query_messages(
            &room,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(alice),
                after_id: first.last_id,
                max: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("query second Alice page");
    assert_eq!(second.messages[0].id, "alice-two");
    assert_eq!(second.count, Some(2));
    assert!(second.complete);

    let bare_room = storage
        .query_messages(
            &room,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(room_jid),
                ..Default::default()
            },
        )
        .await
        .expect("query room by bare JID");
    assert_eq!(bare_room.messages.len(), 3);
    assert_eq!(bare_room.count, Some(3));

    let empty = storage
        .query_messages(
            &room,
            MamArchiveKind::Room,
            &MamQuery {
                with: Some(jid("room@example.com/charlie")),
                ..Default::default()
            },
        )
        .await
        .expect("query absent occupant");
    assert!(empty.messages.is_empty());
    assert_eq!(empty.count, Some(0));
}

#[tokio::test]
async fn test_sqlite_rsm_after_uses_archive_order_not_lexical_id_order() {
    let storage = create_test_storage().await;
    assert_rsm_after_uses_archive_order_not_lexical_id_order(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_after_uses_archive_order_not_lexical_id_order() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_after_uses_archive_order_not_lexical_id_order(&storage).await;
}

async fn assert_rsm_after_uses_archive_order_not_lexical_id_order(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let page_one = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(bodies(&page_one), vec!["one", "two"]);
    assert_eq!(page_one.last_id.as_deref(), Some("a-second"));

    let page_two = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                after_id: page_one.last_id.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(bodies(&page_two), vec!["three", "four"]);
    assert_eq!(page_two.last_id.as_deref(), Some("b-fourth"));

    let page_three = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                after_id: page_two.last_id.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(bodies(&page_three), vec!["five"]);
    assert!(page_three.complete);
}

#[tokio::test]
async fn test_sqlite_rsm_before_uses_archive_order_not_lexical_id_order() {
    let storage = create_test_storage().await;
    assert_rsm_before_uses_archive_order_not_lexical_id_order(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_before_uses_archive_order_not_lexical_id_order() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_before_uses_archive_order_not_lexical_id_order(&storage).await;
}

async fn assert_rsm_before_uses_archive_order_not_lexical_id_order(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let page = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                before_id: Some("x-fifth".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(bodies(&page), vec!["three", "four"]);
    assert_eq!(page.first_id.as_deref(), Some("y-third"));
    assert_eq!(page.last_id.as_deref(), Some("b-fourth"));
}

#[tokio::test]
async fn test_sqlite_rsm_cursors_page_same_timestamp_by_ordinal() {
    let storage = create_test_storage().await;
    assert_rsm_cursors_page_same_timestamp_by_ordinal(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_cursors_page_same_timestamp_by_ordinal() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_cursors_page_same_timestamp_by_ordinal(&storage).await;
}

async fn assert_rsm_cursors_page_same_timestamp_by_ordinal(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let timestamp = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for id in ["id-c", "id-a", "id-d", "id-b"] {
        storage
            .store_message(
                &archive,
                &ArchivedMessage {
                    id: id.to_string(),
                    timestamp,
                    body: Some(id.to_string()),
                    ..archived_groupchat(&archive)
                },
            )
            .await
            .unwrap();
    }

    let after = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                after_id: Some("id-a".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after_ids: Vec<&str> = after.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(after_ids, vec!["id-d", "id-b"]);
    assert_eq!(after.first_id.as_deref(), Some("id-d"));
    assert_eq!(after.last_id.as_deref(), Some("id-b"));
    assert!(after.complete);

    let before = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                before_id: Some("id-b".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let before_ids: Vec<&str> = before.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(before_ids, vec!["id-a", "id-d"]);
    assert_eq!(before.first_id.as_deref(), Some("id-a"));
    assert_eq!(before.last_id.as_deref(), Some("id-d"));
    assert!(!before.complete);
}

#[tokio::test]
async fn test_sqlite_extended_before_id_filters_without_flipping_order() {
    let storage = create_test_storage().await;
    assert_extended_before_id_filters_without_flipping_order(&storage).await;
}

#[tokio::test]
async fn test_inmemory_extended_before_id_filters_without_flipping_order() {
    let storage = InMemoryMamStorage::new();
    assert_extended_before_id_filters_without_flipping_order(&storage).await;
}

async fn assert_extended_before_id_filters_without_flipping_order(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let result = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                filter_before_id: Some("x-fifth".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(bodies(&result), vec!["one", "two", "three", "four"]);
    assert_eq!(result.first_id.as_deref(), Some("z-first"));
    assert_eq!(result.last_id.as_deref(), Some("b-fourth"));
    assert_eq!(result.count, Some(4));
}

#[tokio::test]
async fn test_sqlite_extended_ids_query_returns_specific_messages() {
    let storage = create_test_storage().await;
    assert_extended_ids_query_returns_specific_messages(&storage).await;
}

#[tokio::test]
async fn test_inmemory_extended_ids_query_returns_specific_messages() {
    let storage = InMemoryMamStorage::new();
    assert_extended_ids_query_returns_specific_messages(&storage).await;
}

async fn assert_extended_ids_query_returns_specific_messages(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let result = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                ids: vec!["x-fifth".to_string(), "a-second".to_string()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let ids: Vec<&str> = result
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect();
    assert_eq!(ids, vec!["a-second", "x-fifth"]);
    assert_eq!(bodies(&result), vec!["two", "five"]);
    assert_eq!(result.count, Some(2));
}

async fn store_nonlexical_archive_order_messages(
    storage: &dyn MamStorage,
    archive: &BareJid,
    base: DateTime<Utc>,
) {
    let archive_jid = jid(&archive.to_string());
    for (offset, id, body) in [
        (0, "z-first", "one"),
        (1, "a-second", "two"),
        (2, "y-third", "three"),
        (3, "b-fourth", "four"),
        (4, "x-fifth", "five"),
    ] {
        storage
            .store_message(
                archive,
                &ArchivedMessage {
                    id: id.to_string(),
                    timestamp: base + ChronoDuration::seconds(offset),
                    body: Some(body.to_string()),
                    ..ArchivedMessage::for_test(user_device(), archive_jid.clone())
                },
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn test_sqlite_missing_rsm_cursor_returns_not_found() {
    let storage = create_test_storage().await;
    assert_missing_rsm_cursor_returns_not_found(&storage).await;
}

#[tokio::test]
async fn test_inmemory_missing_rsm_cursor_returns_not_found() {
    let storage = InMemoryMamStorage::new();
    assert_missing_rsm_cursor_returns_not_found(&storage).await;
}

async fn assert_missing_rsm_cursor_returns_not_found(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");
    storage
        .store_message(
            &archive,
            &ArchivedMessage {
                id: "known-id".to_string(),
                body: Some("known".to_string()),
                ..ArchivedMessage::for_test(user_device(), archive_jid)
            },
        )
        .await
        .unwrap();

    let error = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                after_id: Some("missing-id".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("missing cursor must be an error");

    assert!(matches!(error, MamStorageError::NotFound(ref id) if id == "missing-id"));

    let error = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                before_id: Some("missing-before-id".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("missing before cursor must be an error");

    assert!(matches!(error, MamStorageError::NotFound(ref id) if id == "missing-before-id"));

    let error = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                filter_before_id: Some("missing-filter-before-id".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("missing extended before-id must be an error");

    assert!(matches!(error, MamStorageError::NotFound(ref id) if id == "missing-filter-before-id"));

    let error = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                filter_after_id: Some("missing-filter-after-id".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("missing extended after-id must be an error");

    assert!(matches!(error, MamStorageError::NotFound(ref id) if id == "missing-filter-after-id"));

    let error = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                ids: vec!["known-id".to_string(), "missing-query-id".to_string()],
                ..Default::default()
            },
        )
        .await
        .expect_err("missing ids entry must be an error");

    assert!(matches!(error, MamStorageError::NotFound(ref id) if id == "missing-query-id"));
}

#[tokio::test]
async fn test_sqlite_rsm_cursor_outside_query_filters_still_pages() {
    let storage = create_test_storage().await;
    assert_rsm_cursor_outside_query_filters_still_pages(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_cursor_outside_query_filters_still_pages() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_cursor_outside_query_filters_still_pages(&storage).await;
}

async fn assert_rsm_cursor_outside_query_filters_still_pages(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let result = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                start: Some(base + ChronoDuration::seconds(3)),
                after_id: Some("a-second".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(bodies(&result), vec!["four", "five"]);
}

#[tokio::test]
async fn test_sqlite_rsm_max_zero_returns_count_only() {
    let storage = create_test_storage().await;
    assert_rsm_max_zero_returns_count_only(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_max_zero_returns_count_only() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_max_zero_returns_count_only(&storage).await;
}

async fn assert_rsm_max_zero_returns_count_only(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let probe = MamQuery {
        max: Some(0),
        ..Default::default()
    };
    let empty = storage
        .query_messages(&archive, MamArchiveKind::Room, &probe)
        .await
        .unwrap();
    assert_eq!(empty.count, Some(0));
    assert!(empty.complete);

    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let result = storage
        .query_messages(&archive, MamArchiveKind::Room, &probe)
        .await
        .unwrap();

    assert!(result.messages.is_empty());
    assert_eq!(result.first_id, None);
    assert_eq!(result.last_id, None);
    assert_eq!(result.count, Some(5));
    assert!(!result.complete);

    // A count-only probe describes the full filtered set even at its end.
    let after_last = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                after_id: Some("x-fifth".to_string()),
                ..probe
            },
        )
        .await
        .unwrap();
    assert_eq!(after_last.count, Some(5));
    assert!(!after_last.complete);
}

#[tokio::test]
async fn test_sqlite_rsm_empty_edge_pages_omit_first_and_last() {
    let storage = create_test_storage().await;
    assert_rsm_empty_edge_pages_omit_first_and_last(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_empty_edge_pages_omit_first_and_last() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_empty_edge_pages_omit_first_and_last(&storage).await;
}

async fn assert_rsm_empty_edge_pages_omit_first_and_last(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    store_nonlexical_archive_order_messages(storage, &archive, base).await;

    let after_last = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                after_id: Some("x-fifth".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(after_last.messages.is_empty());
    assert!(after_last.complete);
    assert_eq!(after_last.first_id, None);
    assert_eq!(after_last.last_id, None);
    assert_eq!(after_last.count, Some(5));

    let before_first = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(2),
                before_id: Some("z-first".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(before_first.messages.is_empty());
    assert!(before_first.complete);
    assert_eq!(before_first.first_id, None);
    assert_eq!(before_first.last_id, None);
    assert_eq!(before_first.count, Some(5));
}

fn bodies(result: &MamResult) -> Vec<&str> {
    result
        .messages
        .iter()
        .map(|message| message.body.as_deref().unwrap_or(""))
        .collect()
}

#[tokio::test]
async fn test_thread_query_filters_before_pagination_and_count() {
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");

    for msg in [
        ArchivedMessage {
            id: "a-thread-root".to_string(),
            body: Some("root".to_string()),
            ..archived_groupchat(&archive)
        },
        ArchivedMessage {
            id: "b-thread-reply".to_string(),
            thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::root(
                waddle_xmpp_core::mam::ThreadId::try_new("a-thread-root").expect("thread id"),
            )),
            body: Some("reply".to_string()),
            ..archived_groupchat(&archive)
        },
        ArchivedMessage {
            id: "c-legacy-reply".to_string(),
            reply: Some(waddle_xmpp_core::mam::ArchivedReply {
                id: waddle_xmpp_core::mam::RichMessageId::try_new("a-thread-root")
                    .expect("non-empty reply id"),
                to: None,
            }),
            body: Some("legacy".to_string()),
            ..archived_groupchat(&archive)
        },
        ArchivedMessage {
            id: "unrelated".to_string(),
            thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::root(
                waddle_xmpp_core::mam::ThreadId::try_new("other-thread").expect("thread id"),
            )),
            body: Some("unrelated".to_string()),
            ..archived_groupchat(&archive)
        },
    ] {
        storage.store_message(&archive, &msg).await.unwrap();
    }

    let result = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                thread_id: waddle_xmpp_core::mam::ThreadId::try_new("a-thread-root"),
                max: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let ids: Vec<&str> = result
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect();
    assert_eq!(ids, vec!["a-thread-root", "b-thread-reply"]);
    assert_eq!(result.count, Some(3));
    assert!(!result.complete);
}

#[tokio::test]
async fn xep_0313_thread_pages_include_unthreaded_mutations_of_prior_room_replies() {
    assert_room_thread_mutations(&create_test_storage().await).await;
    assert_room_thread_mutations(&InMemoryMamStorage::new()).await;
}

async fn assert_room_thread_mutations(storage: &dyn MamStorage) {
    use waddle_xmpp_core::mam::{
        ArchivedReactionSet, ArchivedRichMessage, ArchivedRichPayload, RichMessageId, ThreadId,
    };
    use waddle_xmpp_core::xep0201::ThreadInfo;
    use waddle_xmpp_core::xep0359::StanzaId;

    let room = bare("room@conference.example.com");
    let bob = jid("room@conference.example.com/bob");
    let thread = ThreadId::try_new("discussion").unwrap();
    let correction = || ArchivedRichPayload::Correction {
        replaces_id: RichMessageId::try_new("wire").unwrap(),
    };
    let reaction = |target: &str| {
        ArchivedRichPayload::Reactions(ArchivedReactionSet {
            target_id: RichMessageId::try_new(target).unwrap(),
            emojis: vec![],
        })
    };
    let mutation = |id: &str, from: Jid, payload| ArchivedMessage {
        id: id.into(),
        from,
        rich: Some(ArchivedRichMessage {
            payload: Some(payload),
            ..Default::default()
        }),
        ..archived_groupchat(&room)
    };
    for msg in [
        mutation("before", bob.clone(), reaction("reply")),
        ArchivedMessage {
            id: "reply".into(),
            stanza_id: Some(StanzaId::new("wire", room.clone().into())),
            thread: Some(ThreadInfo::root(thread.clone())),
            ..archived_groupchat(&room)
        },
        mutation("edit", archive_alice(&room), correction()),
        mutation("forged", bob.clone(), correction()),
        mutation("wrong-id", bob.clone(), reaction("wire")),
        mutation("reaction", bob.clone(), reaction("reply")),
        ArchivedMessage {
            nickname_generation: Some(2),
            ..mutation("new-occupant", archive_alice(&room), correction())
        },
        // The room validator resolves a wire id to its newest preceding
        // row first and only then checks ownership. A collision cannot
        // move an old edit or attach the new occupant's edit to this thread.
        ArchivedMessage {
            id: "collision".into(),
            stanza_id: Some(StanzaId::new("wire", room.clone().into())),
            from: bob.clone(),
            ..archived_groupchat(&room)
        },
        mutation("other-edit", bob, correction()),
        mutation("stale-edit", archive_alice(&room), correction()),
    ] {
        storage.store_message(&room, &msg).await.unwrap();
    }

    let mut query = MamQuery {
        thread_id: Some(thread),
        before_id: Some(String::new()),
        max: Some(2),
        ..Default::default()
    };
    let page = storage
        .query_messages(&room, MamArchiveKind::Room, &query)
        .await
        .unwrap();
    let ids = |page: &MamResult| {
        page.messages
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&page), ["edit", "reaction"]);
    assert_eq!(page.count, Some(3));
    assert_eq!(page.first_index, Some(1));
    assert!(!page.complete);
    assert!(page.messages.iter().all(|m| m.thread.is_none()));
    query.before_id = page.first_id;
    let older = storage
        .query_messages(&room, MamArchiveKind::Room, &query)
        .await
        .unwrap();
    assert_eq!(ids(&older), ["reply"]);
    assert!(older.complete);
}

#[tokio::test]
async fn xep_0313_thread_pages_retain_retractions_without_exposing_tombstone_metadata() {
    assert_thread_retractions(&create_test_storage().await).await;
    assert_thread_retractions(&InMemoryMamStorage::new()).await;
}

async fn assert_thread_retractions(storage: &dyn MamStorage) {
    use waddle_xmpp_core::mam::{
        ArchivedModeration, ArchivedRetraction, ArchivedRichMessage, ArchivedRichPayload,
        ArchivedTombstone, RichMessageId, ThreadId,
    };
    use waddle_xmpp_core::xep0201::ThreadInfo;

    let room = bare("room@conference.example.com");
    let thread = ThreadId::try_new("discussion").unwrap();
    for (reply, removal, moderated) in [("mine", "remove", false), ("theirs", "moderate", true)] {
        let original = ArchivedMessage {
            id: reply.into(),
            thread: Some(ThreadInfo::root(thread.clone())),
            body: Some("removed body".into()),
            ..archived_groupchat(&room)
        };
        storage.store_message(&room, &original).await.unwrap();

        let stamp = Utc::now();
        let target_id = RichMessageId::try_new(reply).unwrap();
        let retraction_id = RichMessageId::try_new(removal);
        let moderation = moderated.then(|| ArchivedModeration {
            target_id: target_id.clone(),
            moderated_by: archive_alice(&room),
            reason: None,
            stamp: Some(stamp),
        });
        let payload = match moderation.clone() {
            Some(data) => ArchivedRichPayload::Moderation(data),
            None => ArchivedRichPayload::Retraction(ArchivedRetraction {
                target_id,
                retraction_id: retraction_id.clone(),
                stamp: Some(stamp),
            }),
        };
        let action = ArchivedMessage {
            id: removal.into(),
            from: if moderated {
                room.clone().into()
            } else {
                archive_alice(&room)
            },
            rich: Some(ArchivedRichMessage {
                payload: Some(payload),
                ..Default::default()
            }),
            ..archived_groupchat(&room)
        };
        storage.store_message(&room, &action).await.unwrap();
        storage
            .replace_with_terminal_tombstone(
                reply,
                ArchivedTombstone {
                    retraction_id,
                    stamp,
                    moderation,
                    reason: None,
                    replaces_id: None,
                    sender_scope: None,
                },
            )
            .await
            .unwrap();
    }
    let mut query = MamQuery {
        thread_id: Some(thread),
        ..Default::default()
    };
    let page = storage
        .query_messages(&room, MamArchiveKind::Room, &query)
        .await
        .unwrap();
    let ids: Vec<_> = page.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["mine", "remove", "theirs", "moderate"]);
    assert!(page
        .messages
        .iter()
        .all(|m| m.thread.is_none() && m.reply.is_none() && m.body.is_none()));
    query.thread_id = ThreadId::try_new("elsewhere");
    let other = storage
        .query_messages(&room, MamArchiveKind::Room, &query)
        .await
        .unwrap();
    assert!(other.messages.is_empty());
}

#[tokio::test]
async fn test_fulltext_query_filters_before_pagination_and_count() {
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");

    for msg in [
        ArchivedMessage {
            id: "a-alpha".to_string(),
            body: Some("release notes alpha".to_string()),
            ..archived_groupchat(&archive)
        },
        ArchivedMessage {
            id: "b-beta".to_string(),
            body: Some("release notes beta".to_string()),
            ..archived_groupchat(&archive)
        },
        ArchivedMessage {
            id: "c-other".to_string(),
            body: Some("standup notes".to_string()),
            ..archived_groupchat(&archive)
        },
    ] {
        storage.store_message(&archive, &msg).await.unwrap();
    }

    let result = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                fulltext: waddle_xmpp_core::mam::RichText::try_new("release notes"),
                max: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let ids: Vec<&str> = result
        .messages
        .iter()
        .map(|message| message.id.as_str())
        .collect();
    assert_eq!(ids, vec!["a-alpha"]);
    assert_eq!(result.count, Some(2));
    assert!(!result.complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tenant_file_backing_persists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = provision_tenant_file(dir.path()).await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");

    {
        let storage = open_tenant_file(&path).await;
        let msg = ArchivedMessage {
            body: Some("persisted".to_string()),
            ..ArchivedMessage::for_test(user_device(), archive_jid.clone())
        };
        storage.store_message(&archive, &msg).await.expect("store");
        close_archive(storage).await;
    }

    let reopened = open_tenant_file(&path).await;
    let result = reopened
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .expect("query");
    assert_eq!(result.messages.len(), 1);
    assert_eq!(result.messages[0].body.as_deref(), Some("persisted"));
}

#[tokio::test]
async fn reaction_round_trips_through_in_memory_storage() {
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");

    let target_id = waddle_xmpp_core::mam::RichMessageId::try_new("room-stanza-original")
        .expect("non-empty target id");
    let thumbs_up =
        waddle_xmpp_core::mam::RichText::try_new("👍").expect("non-empty emoji literal");
    let reactions = waddle_xmpp_core::mam::ArchivedReactionSet {
        target_id: target_id.clone(),
        emojis: vec![thumbs_up.clone()],
    };
    let msg = ArchivedMessage {
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            "room-stanza-reaction",
            archive_jid.clone(),
        )),
        message_type: xmpp_parsers::message::MessageType::Groupchat,
        rich: Some(waddle_xmpp_core::mam::ArchivedRichMessage {
            payload: Some(waddle_xmpp_core::mam::ArchivedRichPayload::Reactions(
                reactions,
            )),
            ..Default::default()
        }),
        ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
    };

    storage.store_message(&archive, &msg).await.expect("store");

    let result = storage
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .expect("query");

    assert_eq!(result.messages.len(), 1);
    let archived = &result.messages[0];
    assert!(
        archived.body.is_none(),
        "reaction-only row must have no body"
    );
    let rich = archived.rich.as_ref().expect("rich payload survives");
    match rich.payload.as_ref() {
        Some(waddle_xmpp_core::mam::ArchivedRichPayload::Reactions(set)) => {
            assert_eq!(set.target_id.as_str(), "room-stanza-original");
            assert_eq!(
                set.emojis.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
                vec!["👍"]
            );
        }
        other => panic!("expected Reactions rich payload, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reaction_round_trips_through_persistent_tenant_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = provision_tenant_file(dir.path()).await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");

    let target_id = waddle_xmpp_core::mam::RichMessageId::try_new("room-stanza-original")
        .expect("non-empty target id");
    let thumbs_up =
        waddle_xmpp_core::mam::RichText::try_new("👍").expect("non-empty emoji literal");

    {
        let storage = open_tenant_file(&path).await;
        let msg = ArchivedMessage {
            stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
                "room-stanza-reaction",
                archive_jid.clone(),
            )),
            message_type: xmpp_parsers::message::MessageType::Groupchat,
            rich: Some(waddle_xmpp_core::mam::ArchivedRichMessage {
                payload: Some(waddle_xmpp_core::mam::ArchivedRichPayload::Reactions(
                    waddle_xmpp_core::mam::ArchivedReactionSet {
                        target_id: target_id.clone(),
                        emojis: vec![thumbs_up.clone()],
                    },
                )),
                ..Default::default()
            }),
            ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
        };
        storage.store_message(&archive, &msg).await.expect("store");
        close_archive(storage).await;
    }

    let reopened = open_tenant_file(&path).await;
    let result = reopened
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .expect("query");

    assert_eq!(result.messages.len(), 1);
    let archived = &result.messages[0];
    let rich = archived
        .rich
        .as_ref()
        .expect("rich payload survives a reopen");
    match rich.payload.as_ref() {
        Some(waddle_xmpp_core::mam::ArchivedRichPayload::Reactions(set)) => {
            assert_eq!(set.target_id.as_str(), "room-stanza-original");
            assert_eq!(
                set.emojis.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
                vec!["👍"]
            );
        }
        other => panic!("expected Reactions rich payload, got {other:?}"),
    }
}

// XEP-0059 §2.5: an empty <before/> element requests the last page of
// results. Regression test for a bug where `before_id = Some("")` was
// collapsed to "no pagination" and the query returned the *first* page
// (oldest N) instead of the last page (newest N).
#[tokio::test]
async fn test_empty_before_returns_last_page() {
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");
    let base = Utc::now();

    for (offset, body) in ["one", "two", "three", "four", "five", "six"]
        .into_iter()
        .enumerate()
    {
        let msg = ArchivedMessage {
            timestamp: base + ChronoDuration::seconds(offset as i64),
            body: Some(body.to_string()),
            ..ArchivedMessage::for_test(user_device(), archive_jid.clone())
        };
        storage.store_message(&archive, &msg).await.unwrap();
    }

    let last_page = storage
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                max: Some(3),
                before_id: Some(String::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let bodies: Vec<&str> = last_page
        .messages
        .iter()
        .map(|m| m.body.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(bodies, vec!["four", "five", "six"]);
    assert!(!last_page.complete);
}

fn archived_groupchat(archive: &BareJid) -> ArchivedMessage {
    ArchivedMessage {
        message_type: xmpp_parsers::message::MessageType::Groupchat,
        ..ArchivedMessage::for_test(archive_alice(archive), jid(&archive.to_string()))
    }
}

#[tokio::test]
async fn xep_0424_tombstone_scrubs_parent_thread_id() {
    // XEP-0424 §Tombstones: replace `<body/>` and any related
    // elements which might leak information. `parent_thread_id`
    // identifies the parent thread and so must be cleared.
    use waddle_xmpp_core::mam::{ArchivedRichMessage, ArchivedTombstone, RichMessageId};

    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");
    let msg = ArchivedMessage {
            body: Some("secret thread content".to_string()),
            stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
                "wire-id-1",
                archive_jid.clone(),
            )),
            thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::child(
                waddle_xmpp_core::mam::ThreadId::try_new("child-thread").expect("thread id"),
                waddle_xmpp_core::mam::ThreadId::try_new("root-thread").expect("parent id"),
            )),
            message_type: xmpp_parsers::message::MessageType::Groupchat,
            stanza_xml: Some(
                "<message xmlns='jabber:client'><body>secret</body><thread parent='root-thread'>child-thread</thread></message>".to_string(),
            ),
            ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
        };
    let archive_id = expect_stored(storage.store_message(&archive, &msg).await.unwrap());

    let tombstone = ArchivedTombstone {
        retraction_id: Some(RichMessageId::try_new("retract-1").expect("rich id")),
        stamp: Utc::now(),
        moderation: None,
        reason: None,
        replaces_id: None,
        sender_scope: None,
    };
    let replaced = storage
        .replace_with_tombstone(&archive_id, tombstone)
        .await
        .unwrap();
    assert!(replaced);

    let row = storage
        .get_message(&archive_id)
        .await
        .unwrap()
        .expect("tombstone row");

    assert!(row.body.is_none(), "body must be cleared");
    assert!(
        row.stanza_xml.is_none(),
        "stanza_xml must be cleared so the original wire form does not leak"
    );
    assert!(
        row.thread.is_none(),
        "thread (id and optional parent) is leak-prone, must be cleared"
    );
    assert!(
        row.reply.is_none(),
        "reply (id and optional sender JID) is leak-prone, must be cleared"
    );

    // The row's rich payload must be the tombstone marker — a
    // `<retracted/>`-only message with no `<thread/>` ever
    // re-emitted on replay.
    let rich = row.rich.expect("tombstone row has rich payload");
    assert!(
        matches!(
            rich,
            ArchivedRichMessage {
                payload: Some(waddle_xmpp_core::mam::ArchivedRichPayload::Tombstone(_)),
                ..
            }
        ),
        "tombstone rich payload variant must be `Tombstone`"
    );
}

#[tokio::test]
async fn xep_0425_moderation_tombstone_scrubs_parent_thread_id() {
    // XEP-0425 §Tombstones uses the same scrub rule as XEP-0424;
    // the only difference is the `<moderated/>` annotation in the
    // rich payload. Same leak-prone fields must be cleared.
    use waddle_xmpp_core::mam::{ArchivedModeration, ArchivedTombstone, RichMessageId};

    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");
    let msg = ArchivedMessage {
            body: Some("moderated content".to_string()),
            stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
                "wire-id-2",
                archive_jid.clone(),
            )),
            thread: Some(waddle_xmpp_core::xep0201::ThreadInfo::child(
                waddle_xmpp_core::mam::ThreadId::try_new("child-thread").expect("thread id"),
                waddle_xmpp_core::mam::ThreadId::try_new("root-thread").expect("parent id"),
            )),
            message_type: xmpp_parsers::message::MessageType::Groupchat,
            stanza_xml: Some(
                "<message xmlns='jabber:client'><body>x</body><thread parent='root-thread'>child-thread</thread></message>".to_string(),
            ),
            ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
        };
    let archive_id = expect_stored(storage.store_message(&archive, &msg).await.unwrap());

    let moderator: jid::Jid = "mod@example.com".parse().expect("jid");
    let tombstone = ArchivedTombstone {
        retraction_id: None,
        stamp: Utc::now(),
        moderation: Some(ArchivedModeration {
            target_id: RichMessageId::try_new("wire-id-2").expect("rich id"),
            moderated_by: moderator,
            stamp: Some(Utc::now()),
            reason: None,
        }),
        reason: None,
        replaces_id: None,
        sender_scope: None,
    };
    storage
        .replace_with_tombstone(&archive_id, tombstone)
        .await
        .unwrap();

    let row = storage
        .get_message(&archive_id)
        .await
        .unwrap()
        .expect("tombstone row");

    assert!(row.thread.is_none());
    assert!(row.body.is_none());
    assert!(row.stanza_xml.is_none());

    // Verify the tombstone is the moderation variant (covers the
    // XEP-0425 path specifically).
    let rich = row.rich.expect("tombstone row has rich payload");
    match rich.payload {
        Some(waddle_xmpp_core::mam::ArchivedRichPayload::Tombstone(t)) => {
            assert!(
                t.moderation.is_some(),
                "moderation tombstone must carry XEP-0425 moderation annotation"
            );
        }
        other => panic!("expected Tombstone, got {other:?}"),
    }
}

#[tokio::test]
async fn xep_0421_tombstones_keep_the_original_authors_occupant_id() {
    // XEP-0421 §Business Rules: the occupant-id MUST be attached to every
    // message a MUC sends, archived tombstones included (XEP-0425 tombstone
    // example). The original row's occupant-id survives the replacement for
    // the retracted message and for each of its XEP-0308 corrections; the
    // real-JID item does not.
    use waddle_xmpp_core::mam::{
        ArchivedOccupantId, ArchivedRichMessage, ArchivedRichPayload, ArchivedTombstone,
        RichMessageId,
    };

    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let archive_jid = jid("room@conference.example.com");
    let occupant = ArchivedOccupantId::try_new("author-occupant-id").expect("occupant id");
    let original = ArchivedMessage {
        id: "oid-original".to_string(),
        body: Some("secret".to_string()),
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            "oid-wire",
            archive_jid.clone(),
        )),
        message_type: xmpp_parsers::message::MessageType::Groupchat,
        rich: Some(ArchivedRichMessage {
            occupant_id: Some(occupant.clone()),
            ..ArchivedRichMessage::default()
        }),
        ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
    };
    let correction = ArchivedMessage {
        id: "oid-correction".to_string(),
        body: Some("secret fixed".to_string()),
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            "oid-fix",
            archive_jid.clone(),
        )),
        message_type: xmpp_parsers::message::MessageType::Groupchat,
        rich: Some(ArchivedRichMessage {
            payload: Some(ArchivedRichPayload::Correction {
                replaces_id: RichMessageId::try_new("oid-wire").expect("rich id"),
            }),
            occupant_id: Some(occupant.clone()),
            ..ArchivedRichMessage::default()
        }),
        ..ArchivedMessage::for_test(archive_alice(&archive), archive_jid.clone())
    };
    storage.store_message(&archive, &original).await.unwrap();
    storage.store_message(&archive, &correction).await.unwrap();

    let tombstone = ArchivedTombstone {
        retraction_id: Some(RichMessageId::try_new("retract-oid").expect("rich id")),
        stamp: Utc::now(),
        moderation: None,
        reason: None,
        replaces_id: None,
        sender_scope: None,
    };
    assert!(storage
        .replace_with_tombstone("oid-original", tombstone)
        .await
        .unwrap());

    for id in ["oid-original", "oid-correction"] {
        let rich = storage
            .get_message(id)
            .await
            .unwrap()
            .expect("tombstone row")
            .rich
            .expect("tombstone rich payload");
        assert!(rich.is_tombstoned(), "{id} is tombstoned");
        assert_eq!(
            rich.occupant_id.as_ref(),
            Some(&occupant),
            "{id} tombstone keeps the author's occupant-id"
        );
        assert!(rich.muc_sender.is_none(), "{id} tombstone drops real JID");
    }
}

#[tokio::test]
async fn xep_0313_tenant_archive_returns_messages_in_commit_order() {
    // XEP-0313 archive order follows commits independently of timestamps and IDs.
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t1 = t0 + chrono::Duration::seconds(10);

    // Earlier message gets the lexicographically *later* id, so id-only
    // ordering would invert the chronological sequence.
    let earlier = ArchivedMessage {
        id: "zzz-earlier".to_string(),
        timestamp: t0,
        body: Some("first".to_string()),
        ..archived_groupchat(&archive)
    };
    let later = ArchivedMessage {
        id: "aaa-later".to_string(),
        timestamp: t1,
        body: Some("second".to_string()),
        ..archived_groupchat(&archive)
    };

    storage.store_message(&archive, &later).await.unwrap();
    storage.store_message(&archive, &earlier).await.unwrap();

    let result = storage
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .unwrap();

    let bodies: Vec<&str> = result
        .messages
        .iter()
        .map(|m| m.body.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        bodies,
        vec!["second", "first"],
        "MAM results must follow commit order"
    );
}

#[tokio::test]
async fn xep_0313_in_memory_archive_returns_messages_in_commit_order() {
    let storage = InMemoryMamStorage::new();
    let archive = bare("room@conference.example.com");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t1 = t0 + chrono::Duration::seconds(10);

    let earlier = ArchivedMessage {
        id: "zzz-earlier".to_string(),
        timestamp: t0,
        body: Some("first".to_string()),
        ..archived_groupchat(&archive)
    };
    let later = ArchivedMessage {
        id: "aaa-later".to_string(),
        timestamp: t1,
        body: Some("second".to_string()),
        ..archived_groupchat(&archive)
    };

    storage.store_message(&archive, &later).await.unwrap();
    storage.store_message(&archive, &earlier).await.unwrap();

    let result = storage
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .unwrap();

    let bodies: Vec<&str> = result
        .messages
        .iter()
        .map(|m| m.body.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        bodies,
        vec!["second", "first"],
        "in-memory MAM ordering must follow insertion order"
    );
}

#[tokio::test]
async fn xep_0313_tenant_archive_uses_commit_order_when_timestamps_match() {
    // XEP-0313 §archive_order warns that "multiple messages may share the
    // same timestamp", so commit ordinals preserve their received order.
    let storage = create_test_storage().await;
    let archive = bare("room@conference.example.com");
    let t = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let first = ArchivedMessage {
        id: "id-001".to_string(),
        timestamp: t,
        body: Some("first".to_string()),
        ..archived_groupchat(&archive)
    };
    let second = ArchivedMessage {
        id: "id-002".to_string(),
        timestamp: t,
        body: Some("second".to_string()),
        ..archived_groupchat(&archive)
    };

    // Insert out of id order to make the assertion meaningful.
    storage.store_message(&archive, &second).await.unwrap();
    storage.store_message(&archive, &first).await.unwrap();

    let result = storage
        .query_messages(&archive, MamArchiveKind::Room, &MamQuery::default())
        .await
        .unwrap();
    let ids: Vec<&str> = result.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["id-002", "id-001"],
        "tied timestamps must follow commit order"
    );
}

/// Build an `ArchivedMessage` that mirrors the production data layout:
///
/// - `archive_id`: canonical XEP-0359 room-stamped UUID — stored in the SQL
///   `id` column (primary key). This is what `MamQuery.stanza_ids` filters
///   against, and what the chat client supplies via `roomAssignedStanzaId`.
/// - `wire_id`: the client's `<message id>` attribute — stored in the SQL
///   `stanza_id` column. Different from `archive_id`.
///
/// See `groupchat_archive.rs:10,94-97` for the authoritative server-side
/// assignment.
fn archived_with_archive_and_wire_id(archive_id: &str, wire_id: &str) -> ArchivedMessage {
    let archive = bare("room@conf.example");
    ArchivedMessage {
        id: archive_id.to_string(),
        stanza_id: Some(waddle_xmpp_core::xep0359::StanzaId::new(
            wire_id.to_string(),
            jid(&archive.to_string()),
        )),
        ..archived_groupchat(&archive)
    }
}

#[tokio::test]
async fn in_memory_query_filters_by_stanza_id() {
    // `MamQuery.stanza_ids` filters by the canonical XEP-0359 room-stamped id,
    // stored in the `id` column (not the `stanza_id` column which holds the
    // wire <message id>). Confirmed against `groupchat_archive.rs:10,94-97`.
    //
    // archive_id "uuid-A/B/C" = canonical room UUID (what pin's target_stanza_id is)
    // wire_id    "wire-A/B/C" = client's <message id> (different column)
    let store = InMemoryMamStorage::new();
    let archive = bare("room@conf.example");

    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-A", "wire-A"),
        )
        .await
        .expect("store m1");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-B", "wire-B"),
        )
        .await
        .expect("store m2");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-C", "wire-C"),
        )
        .await
        .expect("store m3");

    let result = store
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                stanza_ids: vec![filter_id("uuid-A"), filter_id("uuid-C")],
                ..Default::default()
            },
        )
        .await
        .expect("query ok");
    let got: std::collections::HashSet<&str> =
        result.messages.iter().map(|m| m.id.as_str()).collect();
    let want: std::collections::HashSet<&str> = ["uuid-A", "uuid-C"].into_iter().collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn in_memory_query_stanza_id_no_match_returns_empty() {
    let store = InMemoryMamStorage::new();
    let archive = bare("room@conf.example");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-A", "wire-A"),
        )
        .await
        .expect("store m1");

    let result = store
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                stanza_ids: vec![filter_id("uuid-missing")],
                ..Default::default()
            },
        )
        .await
        .expect("query ok");
    assert!(result.messages.is_empty());
    assert!(result.complete);
}

#[tokio::test]
async fn tenant_query_filters_by_stanza_id() {
    // `MamQuery.stanza_ids` filters by the canonical XEP-0359 room-stamped id,
    // stored in the `id` column (not the `stanza_id` column which holds the
    // wire <message id>). Confirmed against `groupchat_archive.rs:10,94-97`.
    //
    // archive_id "uuid-A/B/C" = canonical room UUID (what pin's target_stanza_id is)
    // wire_id    "wire-A/B/C" = client's <message id> (different column)
    let store = create_test_storage().await;
    let archive = bare("room@conf.example");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-A", "wire-A"),
        )
        .await
        .expect("store m1");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-B", "wire-B"),
        )
        .await
        .expect("store m2");
    store
        .store_message(
            &archive,
            &archived_with_archive_and_wire_id("uuid-C", "wire-C"),
        )
        .await
        .expect("store m3");

    let result = store
        .query_messages(
            &archive,
            MamArchiveKind::Room,
            &MamQuery {
                stanza_ids: vec![filter_id("uuid-B"), filter_id("uuid-C")],
                ..Default::default()
            },
        )
        .await
        .expect("query ok");
    let got: std::collections::HashSet<&str> =
        result.messages.iter().map(|m| m.id.as_str()).collect();
    let want: std::collections::HashSet<&str> = ["uuid-B", "uuid-C"].into_iter().collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn ordinal_boundaries_ignore_backdated_timestamps() {
    let sqlite = create_test_storage().await;
    let memory = InMemoryMamStorage::new();
    for storage in [&sqlite as &dyn MamStorage, &memory as &dyn MamStorage] {
        let archive = bare("ordinal@conference.example.com");
        let base = Utc::now();
        for (offset, id) in ["id-003", "id-002", "id-001"].into_iter().enumerate() {
            storage
                .store_message(
                    &archive,
                    &ArchivedMessage {
                        id: id.into(),
                        timestamp: base - ChronoDuration::seconds(offset as i64),
                        ..archived_groupchat(&archive)
                    },
                )
                .await
                .unwrap();
        }
        for (query, expected) in [
            (MamQuery::default(), vec!["id-003", "id-002", "id-001"]),
            (
                MamQuery {
                    before_id: Some("id-002".into()),
                    ..Default::default()
                },
                vec!["id-003"],
            ),
            (
                MamQuery {
                    after_id: Some("id-002".into()),
                    ..Default::default()
                },
                vec!["id-001"],
            ),
            (
                MamQuery {
                    filter_before_id: Some("id-002".into()),
                    ..Default::default()
                },
                vec!["id-003"],
            ),
            (
                MamQuery {
                    filter_after_id: Some("id-002".into()),
                    ..Default::default()
                },
                vec!["id-001"],
            ),
        ] {
            let page = storage
                .query_messages(&archive, MamArchiveKind::Room, &query)
                .await
                .unwrap();
            assert_eq!(
                page.messages
                    .iter()
                    .map(|message| message.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(page
                .messages
                .iter()
                .all(|message| message.ordinal.is_some()));
        }
    }
}

#[tokio::test]
async fn ordinal_lookup_semantics_match_sqlite_and_memory() {
    use waddle_xmpp_core::xep0359::{OriginId, StanzaId};

    let sqlite = create_test_storage().await;
    let memory = InMemoryMamStorage::new();
    for storage in [&sqlite as &dyn MamStorage, &memory as &dyn MamStorage] {
        let archive = bare("lookup@conference.example.com");
        let sender = archive_alice(&archive);
        let base = Utc::now();
        for (offset, id) in ["id-002", "id-001"].into_iter().enumerate() {
            storage
                .store_message(
                    &archive,
                    &ArchivedMessage {
                        id: id.into(),
                        timestamp: base - ChronoDuration::seconds(offset as i64),
                        from: sender.clone(),
                        stanza_id: Some(StanzaId::new("shared-wire", Jid::from(archive.clone()))),
                        origin_id: Some(OriginId::new("shared-origin")),
                        ..archived_groupchat(&archive)
                    },
                )
                .await
                .unwrap();
        }
        for message in [
            storage
                .get_message_by_stanza_id(&archive, "shared-origin")
                .await
                .unwrap(),
            storage
                .get_message_by_message_id(&archive, "shared-wire")
                .await
                .unwrap(),
            storage
                .get_message_by_archive_or_stanza_id(&archive, "shared-wire")
                .await
                .unwrap(),
        ] {
            assert_eq!(message.unwrap().id, "id-001");
        }
        let first = storage
            .get_message_by_sender_and_origin_id(
                &archive,
                MamArchiveKind::Room,
                &sender,
                &OriginId::new("shared-origin"),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.id, "id-002");
    }
}

// XEP-0059 §2.6 `<index/>` and the `index` attribute of `<first/>`.

#[tokio::test]
async fn test_sqlite_rsm_index_pages_from_position_and_reports_first_index() {
    let storage = create_test_storage().await;
    assert_rsm_index_pages_from_position_and_reports_first_index(&storage).await;
}

#[tokio::test]
async fn test_inmemory_rsm_index_pages_from_position_and_reports_first_index() {
    let storage = InMemoryMamStorage::new();
    assert_rsm_index_pages_from_position_and_reports_first_index(&storage).await;
}

async fn assert_rsm_index_pages_from_position_and_reports_first_index(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    store_nonlexical_archive_order_messages(storage, &archive, Utc::now()).await;
    let page = |query: MamQuery| {
        let archive = &archive;
        async move {
            storage
                .query_messages(archive, MamArchiveKind::Room, &query)
                .await
                .unwrap()
        }
    };

    // Archive order is z-first, a-second, y-third, b-fourth, x-fifth.
    let by_index = page(MamQuery {
        max: Some(2),
        index: Some(2),
        ..Default::default()
    })
    .await;
    assert_eq!(bodies(&by_index), vec!["three", "four"]);
    assert_eq!(by_index.first_id.as_deref(), Some("y-third"));
    assert_eq!(by_index.last_id.as_deref(), Some("b-fourth"));
    assert_eq!(by_index.first_index, Some(2));
    assert_eq!(by_index.count, Some(5));
    assert!(!by_index.complete);

    // The last page of the set ends at the count.
    let tail = page(MamQuery {
        max: Some(2),
        index: Some(4),
        ..Default::default()
    })
    .await;
    assert_eq!(bodies(&tail), vec!["five"]);
    assert_eq!(tail.first_index, Some(4));
    assert!(tail.complete);

    // An index at or past the count yields an empty page without first/last.
    let past = page(MamQuery {
        max: Some(2),
        index: Some(5),
        ..Default::default()
    })
    .await;
    assert!(past.messages.is_empty());
    assert!(past.complete);
    assert_eq!(past.first_id, None);
    assert_eq!(past.first_index, None);
    assert_eq!(past.count, Some(5));

    // Index 0 is the first item of the full set.
    let head = page(MamQuery {
        max: Some(1),
        index: Some(0),
        ..Default::default()
    })
    .await;
    assert_eq!(head.first_id.as_deref(), Some("z-first"));
    assert_eq!(head.first_index, Some(0));

    // Cursor-paged pages report their position as well.
    let after = page(MamQuery {
        max: Some(2),
        after_id: Some("a-second".to_string()),
        ..Default::default()
    })
    .await;
    assert_eq!(after.first_id.as_deref(), Some("y-third"));
    assert_eq!(after.first_index, Some(2));
    let last_page = page(MamQuery {
        max: Some(2),
        before_id: Some(String::new()),
        ..Default::default()
    })
    .await;
    assert_eq!(bodies(&last_page), vec!["four", "five"]);
    assert_eq!(last_page.first_index, Some(3));

    // The index counts within the filtered set, not the whole archive.
    let filtered = page(MamQuery {
        max: Some(5),
        filter_after_id: Some("a-second".to_string()),
        index: Some(1),
        ..Default::default()
    })
    .await;
    assert_eq!(bodies(&filtered), vec!["four", "five"]);
    assert_eq!(filtered.first_index, Some(1));
    assert_eq!(filtered.count, Some(3));
}

#[tokio::test]
async fn test_sqlite_archive_bounds_report_first_and_last_message() {
    let storage = create_test_storage().await;
    assert_archive_bounds_report_first_and_last_message(&storage).await;
}

#[tokio::test]
async fn test_inmemory_archive_bounds_report_first_and_last_message() {
    let storage = InMemoryMamStorage::new();
    assert_archive_bounds_report_first_and_last_message(&storage).await;
}

async fn assert_archive_bounds_report_first_and_last_message(storage: &dyn MamStorage) {
    let archive = bare("room@conference.example.com");
    let base = Utc::now();
    assert_eq!(
        storage
            .archive_bounds(&archive, MamArchiveKind::Room, None)
            .await
            .unwrap(),
        None,
        "an empty archive has no bounds"
    );
    store_nonlexical_archive_order_messages(storage, &archive, base).await;
    let bounds = storage
        .archive_bounds(&archive, MamArchiveKind::Room, None)
        .await
        .unwrap()
        .expect("non-empty archive");
    assert_eq!(bounds.start.id, "z-first");
    assert_eq!(bounds.end.id, "x-fifth");
    assert!(bounds.start.timestamp < bounds.end.timestamp);

    // A requester whose view starts later sees only what it may read.
    let restricted = storage
        .archive_bounds(
            &archive,
            MamArchiveKind::Room,
            Some(base + ChronoDuration::seconds(2)),
        )
        .await
        .unwrap()
        .expect("messages remain visible");
    assert_eq!(restricted.start.id, "y-third");
    assert_eq!(restricted.end.id, "x-fifth");
    assert_eq!(
        storage
            .archive_bounds(
                &archive,
                MamArchiveKind::Room,
                Some(base + ChronoDuration::seconds(60))
            )
            .await
            .unwrap(),
        None
    );
}
