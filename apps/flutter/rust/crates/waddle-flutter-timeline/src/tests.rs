use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};

use crate::{TimelineCommand, TimelineSnapshot, TimelineStore};

const ROOM: &str = "general@rooms.example.org";
const ACCOUNT: &str = "david@example.org";

fn apply(store: &mut TimelineStore, method: &str, args: Value) -> TimelineSnapshot {
    let command: TimelineCommand = serde_json::from_value(json!({"method":method,"args":args}))
        .expect("valid typed boundary request");
    store.execute(command).expect("valid store operation")
}

fn ingest(store: &mut TimelineStore, messages: Value, archived: bool) -> TimelineSnapshot {
    apply(
        store,
        "timeline_ingest",
        json!({
            "conversation_jid":ROOM, "account_jid":ACCOUNT,"group":true,"own_nick":"david",
            "messages":messages,"archived":archived,"complete":archived,"received_at_ms":9000,
        }),
    )
}

fn room_message(author: &str, id: &str, body: &str) -> Value {
    json!({
        "id":id,"origin_id":id,"from":format!("{ROOM}/{author}"),
        "message_type":"groupchat","body":body,"timestamp":"2026-10-31T10:00:00Z",
        "stanza_id":"untrusted-convenience-id","stanza_id_by":"mallory@example.org",
        "stanza_ids":[{"id":format!("archive-{id}"),"by":ROOM}],
    })
}

fn assert_index_matches_scan(store: &TimelineStore, indexed: &TimelineSnapshot) {
    let room = ROOM.parse().expect("room JID");
    let scanned = store.snapshot_by_scan(&room).expect("conversation exists");
    assert_eq!(
        serde_json::to_value(indexed).expect("indexed snapshot"),
        serde_json::to_value(scanned).expect("scanned snapshot")
    );
}

#[test]
fn metadata_index_keeps_trusted_and_chosen_ids_separate() {
    let mut store = TimelineStore::new();
    let mut first = room_message("alex", "trusted-a", "first");
    first["stanza_ids"] = json!([{"id":"trusted-a","by":ROOM}]);
    first["_author_stamp"] = json!("alice@example.org");
    first["thread"] = json!("first-thread");
    let snapshot = ingest(&mut store, json!([first.clone()]), false);
    assert_index_matches_scan(&store, &snapshot);

    let mut same_actor = room_message("alex", "trusted-a", "second");
    same_actor["stanza_ids"] = json!([{"id":"trusted-b","by":ROOM}]);
    same_actor["_author_stamp"] = json!("alice@example.org");
    same_actor["thread"] = json!("second-thread");
    let mut other_actor = room_message("bob", "trusted-a", "third");
    other_actor["stanza_ids"] = json!([{"id":"trusted-c","by":ROOM}]);
    other_actor["_author_stamp"] = json!("bob@example.org");
    let snapshot = ingest(&mut store, json!([same_actor, other_actor]), false);
    assert_index_matches_scan(&store, &snapshot);
    assert_eq!(snapshot.items.len(), 3);
    let a = snapshot
        .items
        .iter()
        .find(|item| item.id == "trusted-a")
        .expect("first row");
    assert_eq!(a.archive_id.as_deref(), Some("trusted-a"));
    assert_eq!(a.thread.as_deref(), Some("first-thread"));
    assert_eq!(a.identity_ids, ["trusted-a"]);
    let b = snapshot
        .items
        .iter()
        .find(|item| item.id == "trusted-b")
        .expect("second row");
    assert_eq!(b.archive_id.as_deref(), Some("trusted-b"));
    assert_eq!(b.thread.as_deref(), Some("second-thread"));

    first["thread"] = json!("replayed-thread");
    let snapshot = ingest(&mut store, json!([first.clone(), first]), false);
    assert_index_matches_scan(&store, &snapshot);
    let a = snapshot
        .items
        .iter()
        .find(|item| item.id == "trusted-a")
        .expect("first row");
    assert_eq!(a.thread.as_deref(), Some("replayed-thread"));
    assert_eq!(a.identity_ids, ["trusted-a"]);
}

#[test]
fn origin_row_accepts_only_unambiguous_archived_identity() {
    let mut store = TimelineStore::new();
    let mut live = room_message("alex", "chosen", "first");
    live["stanza_ids"] = json!([]);
    live["stanza_id"] = Value::Null;
    live["stanza_id_by"] = Value::Null;
    live["_author_stamp"] = json!("alice@example.org");
    let snapshot = ingest(&mut store, json!([live.clone()]), false);
    assert_index_matches_scan(&store, &snapshot);
    assert_eq!(snapshot.items[0].archive_id, None);

    let mut archive = live;
    archive["mam_id"] = json!("archive-a");
    archive["author_real_jid"] = json!("alice@example.org");
    let snapshot = ingest(&mut store, json!([archive.clone()]), true);
    assert_index_matches_scan(&store, &snapshot);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].id, "chosen");
    assert_eq!(snapshot.items[0].archive_id.as_deref(), Some("archive-a"));

    archive["mam_id"] = json!("archive-b");
    let snapshot = ingest(&mut store, json!([archive]), true);
    assert_index_matches_scan(&store, &snapshot);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].archive_id, None);
    assert_eq!(snapshot.items[0].identity_ids, ["chosen"]);
}

#[test]
fn local_echo_metadata_is_not_taken_from_a_distinct_archive() {
    for archive_id in ["archive", "origin"] {
        for body in ["local body", "other body"] {
            let mut store = TimelineStore::new();
            let _ = apply(
                &mut store,
                "timeline_local_echo",
                json!({
                    "conversation_jid":ROOM,"account_jid":ACCOUNT,"group":true,"own_nick":"david",
                    "origin_id":"origin","body":"local body","timestamp_ms":1,
                    "thread":"local-thread"
                }),
            );
            let mut archive = room_message("david", "origin", body);
            archive["mam_id"] = json!(archive_id);
            archive["author_real_jid"] = json!(ACCOUNT);
            archive["thread"] = json!("archive-thread");
            let snapshot = ingest(&mut store, json!([archive]), true);
            assert_index_matches_scan(&store, &snapshot);
            assert_eq!(snapshot.items.len(), 2);
            let local = snapshot
                .items
                .iter()
                .find(|item| item.local_echo)
                .expect("local echo kept");
            assert_eq!(local.id, "origin");
            assert_eq!(local.body, "local body");
            assert_eq!(local.archive_id, None);
            assert_eq!(local.thread.as_deref(), Some("local-thread"));
            let local_json = serde_json::to_value(local).expect("local projection");
            assert_eq!(local_json["identity_kind"], "origin");

            let archived = snapshot
                .items
                .iter()
                .find(|item| !item.local_echo)
                .expect("archived row kept separate");
            assert_eq!(archived.id, archive_id);
            assert_eq!(archived.body, body);
            assert_eq!(archived.archive_id.as_deref(), Some(archive_id));
            assert_eq!(archived.thread.as_deref(), Some("archive-thread"));
            let archived_json = serde_json::to_value(archived).expect("archived projection");
            assert_eq!(archived_json["identity_kind"], "stanza");
        }
    }
}

#[test]
fn plaintext_and_encrypted_hashes_survive_the_typed_timeline() {
    let digest = STANDARD.encode([7_u8; 32]);
    let mut original = room_message("alex", "file", "");
    original["shared_files"] = json!([{
        "url":"https://files.example.org/file",
        "name":"file.png",
        "media_type":"image/png",
        "size":3,
        "hashes":[{"algo":"sha-256","value_b64":digest}],
        "encrypted":{
            "cipher":"urn:xmpp:ciphers:aes-256-gcm-nopadding:0",
            "key_b64":"key","iv_b64":"iv",
            "hashes":[{"algo":"sha-256","value_b64":"ciphertext-digest"}],
            "sources":["https://files.example.org/file"]
        }
    }]);
    let mut store = TimelineStore::new();
    let snapshot = ingest(&mut store, json!([original]), false);
    let file = &snapshot.items[0].attachments[0];
    assert_eq!(file.hashes[0].value_b64, digest);
    assert_eq!(
        file.encryption.as_ref().expect("encrypted").sha256_b64,
        ["ciphertext-digest"]
    );
    let serialized = serde_json::to_value(&snapshot).expect("serialize snapshot");
    assert_eq!(
        serialized["items"][0]["attachments"][0]["hashes"][0]["value_b64"],
        digest
    );

    let local = apply(
        &mut store,
        "timeline_local_echo",
        json!({
            "conversation_jid":ROOM,"account_jid":ACCOUNT,"group":true,"own_nick":"david",
            "origin_id":"local","body":"","timestamp_ms":1,
            "attachments":[{"url":"https://files.example.org/local","hashes":[
                {"algo":"sha-256","value_b64":digest}
            ]}]
        }),
    );
    let local_file = &local
        .items
        .iter()
        .find(|item| item.own)
        .expect("local echo")
        .attachments[0];
    assert_eq!(local_file.hashes[0].value_b64, digest);
}

#[test]
fn absent_hashes_remain_optional_but_invalid_sha256_is_not_dropped() {
    let mut original = room_message("alex", "file", "");
    original["shared_files"] = json!([
        {"url":"https://files.example.org/legacy"},
        {"url":"https://files.example.org/invalid","hashes":[
            {"algo":"sha-256","value_b64":"not-base64"}
        ]}
    ]);
    let mut store = TimelineStore::new();
    let snapshot = ingest(&mut store, json!([original]), false);
    let files = &snapshot.items[0].attachments;
    assert!(files[0].hashes.is_empty());
    assert_eq!(files[1].hashes.len(), 1);
    assert_eq!(files[1].hashes[0].value_b64, "");
}

#[test]
fn spoofed_stanza_authority_cannot_become_a_room_action_target() {
    let mut store = TimelineStore::new();
    let mut message = room_message("alex", "origin", "hello");
    message["stanza_ids"] = json!([{"id":"spoofed","by":"mallory@example.org"}]);
    let snapshot = ingest(&mut store, json!([message]), false);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].id, "origin");
    assert_eq!(snapshot.items[0].reference_id, None);
    assert_eq!(snapshot.items[0].archive_id, None);
    assert_eq!(snapshot.items[0].correction_id.as_deref(), Some("origin"));
}

#[test]
fn corrections_are_author_checked_buffered_and_latest_wins() {
    let mut store = TimelineStore::new();
    let mut attacker = room_message("mallory", "bad-edit", "forged edit");
    attacker["replaces_id"] = json!("original");
    attacker["timestamp"] = json!("2026-10-31T10:04:00Z");
    let mut newer = room_message("alex", "new-edit", "latest correction");
    newer["replaces_id"] = json!("original");
    newer["timestamp"] = json!("2026-10-31T10:03:00Z");
    let mut older = room_message("alex", "old-edit", "old correction");
    older["replaces_id"] = json!("original");
    older["timestamp"] = json!("2026-10-31T10:02:00Z");
    let _ = ingest(&mut store, json!([attacker, newer, older]), false);
    let snapshot = ingest(
        &mut store,
        json!([room_message("alex", "original", "original body")]),
        false,
    );
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].body, "latest correction");
    assert!(snapshot.items[0].edited);
}

#[test]
fn own_echo_history_and_late_failure_dedupe_with_acceptance_precedence() {
    let mut store = TimelineStore::new();
    let _ = apply(
        &mut store,
        "timeline_local_echo",
        json!({
            "conversation_jid":ROOM,"account_jid":ACCOUNT,"group":true,"own_nick":"david",
            "origin_id":"origin","body":"Hello","timestamp_ms":1,
        }),
    );
    let live = room_message("david", "origin", "Hello");
    let _ = ingest(&mut store, json!([live.clone()]), false);
    let mut archived = live;
    archived["mam_id"] = json!("archive-origin");
    archived["author_real_jid"] = json!(ACCOUNT);
    let _ = ingest(&mut store, json!([archived]), true);
    let snapshot = apply(
        &mut store,
        "timeline_delivery",
        json!({
            "conversation_jid":ROOM,"origin_id":"origin","delivery":"failed"
        }),
    );
    assert_eq!(snapshot.items.len(), 1);
    assert!(snapshot.items[0].own);
    assert_eq!(snapshot.items[0].delivery, "sent");
    assert_eq!(
        snapshot.items[0]
            .archive_by
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some(ROOM)
    );
}

#[test]
fn moderation_only_from_bare_room_and_reaction_sets_replace() {
    let mut store = TimelineStore::new();
    let original = room_message("alex", "original", "hello");
    let mut reaction = room_message("sam", "reaction", "");
    reaction["body"] = Value::Null;
    reaction["reaction_target_id"] = json!("archive-original");
    reaction["reaction_emojis"] = json!(["👍", "👍"]);
    let mut forged = room_message("mallory", "moderate", "");
    forged["body"] = Value::Null;
    forged["moderation_target_id"] = json!("archive-original");
    let snapshot = ingest(&mut store, json!([original, reaction, forged]), false);
    assert!(!snapshot.items[0].retracted);
    assert_eq!(snapshot.items[0].reactions[0].count, 1);
    let snapshot = ingest(
        &mut store,
        json!([{
            "from":ROOM,"message_type":"groupchat","moderation_target_id":"archive-original"
        }]),
        false,
    );
    assert!(snapshot.items[0].retracted);
}

#[test]
fn direct_messages_reject_foreign_conversations_and_only_trust_account_archive() {
    let mut store = TimelineStore::new();
    let snapshot = apply(
        &mut store,
        "timeline_ingest",
        json!({
            "conversation_jid":"alex@example.org","account_jid":ACCOUNT,"group":false,
            "messages":[{
                "id":"wrong","from":"mallory@example.org/phone","message_type":"chat","body":"foreign"
            },{
                "id":"sender-id","from":"alex@example.org/phone","message_type":"chat","body":"hello",
                "displayed_marker_requested":true,
                "stanza_ids":[{"id":"spoofed","by":"mallory@example.org"},{"id":"verified","by":"example.org"}]
            }]
        }),
    );
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].id, "verified");
    assert_eq!(snapshot.items[0].reference_id.as_deref(), Some("sender-id"));
    assert_eq!(
        snapshot.items[0]
            .archive_by
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("example.org")
    );
    assert!(snapshot.items[0].marker_requested);
}

#[test]
fn account_changes_require_an_explicit_reset() {
    let mut store = TimelineStore::new();
    let _ = ingest(&mut store, json!([]), false);
    let command = serde_json::from_value(json!({"method":"timeline_ingest","args":{
        "conversation_jid":ROOM,"account_jid":"other@example.org","group":true,"messages":[]
    }}))
    .expect("request");
    assert!(store.execute(command).is_err());
    let _ = apply(&mut store, "timeline_reset", json!({}));
    let snapshot = apply(
        &mut store,
        "timeline_snapshot",
        json!({"conversation_jid":ROOM}),
    );
    assert!(snapshot.items.is_empty());
}

#[test]
fn call_anchors_without_body_and_messages_without_origin_id_remain_visible() {
    let mut store = TimelineStore::new();
    let snapshot = ingest(
        &mut store,
        json!([{
            "id":"call", "from":"general@rooms.example.org/alex", "message_type":"groupchat",
            "stanza_ids":[{"id":"room-call","by":ROOM}],
            "call_thread":{"kind":"muc","sid":"sid","media":["audio"],"initiator":"alex@example.org","started":"2026-10-31T10:00:00Z"}
        },{
            "id":"legacy","from":"general@rooms.example.org/alex","message_type":"groupchat","body":"Legacy text",
            "stanza_ids":[{"id":"untrusted-full","by":"general@rooms.example.org/attacker"}]
        }]),
        false,
    );
    assert_eq!(snapshot.items.len(), 2);
    assert_eq!(snapshot.items[0].id, "room-call");
    assert_eq!(snapshot.items[0].identity_ids, vec!["call", "room-call"]);
    assert_eq!(snapshot.items[1].id, "legacy");
    assert_eq!(snapshot.items[1].reference_id, None);
}

#[test]
fn judgment_authority_and_exact_revision_survive_both_binding_enum_shapes() {
    let mut store = TimelineStore::new();
    let original = room_message("alex", "original", "hello");
    let make_scores = |from: &str, by: &str, category: &str| {
        json!({
            "from":from,"message_type":"groupchat","safety_scores":{
                "target_origin_id":"original","target_stanza_id":"archive-original","target_stanza_by":by,
                "source_revision_id":"archive-original","scores":{"model_version":"v1","scores":[{
                    "category":category,"probability":0.9,"taxonomy_version":"v1"
                }]}
            }
        })
    };
    let _ = ingest(&mut store, json!([original]), false);
    let forged = ingest(
        &mut store,
        json!([make_scores(
            "general@rooms.example.org/mallory",
            ROOM,
            "hate_speech"
        )]),
        false,
    );
    assert!(forged.items[0].scores.is_none());
    let forged = ingest(
        &mut store,
        json!([make_scores(ROOM, "other@rooms.example.org", "HateSpeech")]),
        false,
    );
    assert!(forged.items[0].scores.is_none());
    let valid = ingest(
        &mut store,
        json!([make_scores(ROOM, ROOM, "hate_speech")]),
        false,
    );
    assert_eq!(
        valid.items[0].scores.as_ref().expect("scores").scores.len(),
        1
    );
    assert_eq!(valid.items[0].score_badges, ["Hate speech"]);
    let question = ingest(
        &mut store,
        json!([make_scores(ROOM, ROOM, "IsQuestion")]),
        false,
    );
    assert_eq!(question.items[0].score_badges, ["Question"]);
}

#[test]
fn native_and_browser_carbon_dtos_produce_the_same_canonical_message() {
    let ingest_carbon = |carbon| {
        let mut store = TimelineStore::new();
        apply(
            &mut store,
            "timeline_ingest",
            json!({
                "conversation_jid":"alex@example.org","account_jid":ACCOUNT,"group":false,
                "messages":[{"id":"sent","from":ACCOUNT,"to":"alex@example.org/phone","message_type":"chat",
                    "body":"sent on another device","carbon":carbon}]
            }),
        )
    };
    let native = ingest_carbon(json!("sent"));
    let browser = ingest_carbon(json!({"sent":true,"received":false}));
    assert_eq!(
        serde_json::to_value(&native).expect("snapshot"),
        serde_json::to_value(&browser).expect("snapshot")
    );
    assert!(native.items[0].own);
    assert_eq!(native.items[0].author_id.as_deref(), Some(ACCOUNT));
    assert!(
        serde_json::from_value::<TimelineCommand>(json!({"method":"timeline_ingest","args":{
            "conversation_jid":"alex@example.org","account_jid":ACCOUNT,"group":false,
            "messages":[{"carbon":{"sent":true,"received":true}}]
        }}))
        .is_err()
    );
}

#[test]
fn native_and_browser_archived_call_only_dtos_remain_visible() {
    let ingest_call = |kind| {
        let mut store = TimelineStore::new();
        apply(
            &mut store,
            "timeline_ingest",
            json!({
                "conversation_jid":"alex@example.org","account_jid":ACCOUNT,"group":false,"archived":true,
                "messages":[{"mam_id":"call-archive","id":"call-propose","from":"alex@example.org/phone","to":ACCOUNT,"message_type":"chat",
                    "call_event":{"from":"alex@example.org/phone","to":ACCOUNT,"sid":"call-session","kind":kind}}]
            }),
        )
    };
    let native = ingest_call(json!({"type":"propose","media":{"audio":true,"video":false}}));
    let browser = ingest_call(json!("propose"));
    assert_eq!(native.items.len(), 1);
    assert_eq!(native.items[0].id, "call-archive");
    assert_eq!(native.items[0].body, "");
    assert_eq!(
        serde_json::to_value(native).expect("snapshot"),
        serde_json::to_value(browser).expect("snapshot")
    );
}

#[test]
fn live_presence_stamps_prevent_a_new_nickname_owner_editing_archive_history() {
    let mut store = TimelineStore::new();
    let mut archived = room_message("alex", "original", "Alex's text");
    archived["mam_id"] = json!("archive-original");
    archived["author_real_jid"] = json!("alex@example.org");
    let _ = ingest(&mut store, json!([archived]), true);
    let mut attacker = room_message("alex", "attack", "Mallory's edit");
    attacker["replaces_id"] = json!("original");
    attacker["_author_stamp"] = json!("mallory@example.org");
    attacker["timestamp"] = json!("2026-10-31T10:05:00Z");
    let snapshot = ingest(&mut store, json!([attacker]), false);
    assert_eq!(snapshot.items[0].body, "Alex's text");
    assert!(!snapshot.items[0].edited);
    let mut unstamped = room_message("alex", "unstamped", "Untrusted claim");
    unstamped["replaces_id"] = json!("original");
    unstamped["author_real_jid"] = json!("alex@example.org");
    let snapshot = ingest(&mut store, json!([unstamped]), false);
    assert_eq!(
        snapshot.items[0].body, "Alex's text",
        "live archive-shaped claims are not presence attribution"
    );
    let mut author = room_message("alex", "valid-edit", "Alex's correction");
    author["replaces_id"] = json!("original");
    author["_author_stamp"] = json!("alex@example.org");
    author["timestamp"] = json!("2026-10-31T10:06:00Z");
    let snapshot = ingest(&mut store, json!([author]), false);
    assert_eq!(snapshot.items[0].body, "Alex's correction");
    assert!(snapshot.items[0].edited);
}

#[test]
fn verified_current_self_nickname_supplies_identity_for_own_live_edits() {
    let mut store = TimelineStore::new();
    let mut archived = room_message("david", "original", "My original text");
    archived["mam_id"] = json!("archive-original");
    archived["author_real_jid"] = json!(ACCOUNT);
    let _ = ingest(&mut store, json!([archived]), true);
    let mut edit = room_message("david", "edit", "My correction");
    edit["replaces_id"] = json!("original");
    edit["timestamp"] = json!("2026-10-31T10:05:00Z");
    let snapshot = ingest(&mut store, json!([edit]), false);
    assert_eq!(snapshot.items[0].body, "My correction");
    assert!(snapshot.items[0].own);
    assert_eq!(snapshot.items[0].author_id.as_deref(), Some(ACCOUNT));
}

#[test]
fn rejected_delivery_preserves_rejection_reason() {
    let mut store = TimelineStore::new();
    let _ = apply(
        &mut store,
        "timeline_local_echo",
        json!({
            "conversation_jid": ROOM,
            "account_jid": ACCOUNT,
            "group": true,
            "own_nick": "david",
            "origin_id": "rejected-origin",
            "body": "secret",
            "timestamp_ms": 100
        }),
    );
    let snapshot = apply(
        &mut store,
        "timeline_delivery",
        json!({
            "conversation_jid": ROOM,
            "origin_id": "rejected-origin",
            "delivery": "rejected",
            "reason": "forbidden: members only"
        }),
    );
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].delivery, "failed");
    assert_eq!(
        snapshot.items[0].rejection_reason.as_deref(),
        Some("forbidden: members only")
    );
}

#[test]
fn bodyless_shared_files_stay_visible_and_bare_room_pin_or_subject_rows_are_filtered() {
    let mut store = TimelineStore::new();
    let digest = STANDARD.encode([3_u8; 32]);
    let file_only = json!({
        "id": "file-only",
        "origin_id": "file-only",
        "from": format!("{ROOM}/alex"),
        "message_type": "groupchat",
        "timestamp": "2026-10-31T10:00:00Z",
        "stanza_ids": [{"id": "archive-file-only", "by": ROOM}],
        "shared_files": [{
            "url": "https://files.example.org/photo.png",
            "name": "photo.png",
            "media_type": "image/png",
            "size": 42,
            "hashes": [{"algo": "sha-256", "value_b64": digest}],
            "disposition": "inline"
        }]
    });
    let bare_pin = json!({
        "id": "pin-broadcast",
        "from": ROOM,
        "message_type": "groupchat",
        "pin_event": {
            "action": "pinned",
            "target_stanza_id": "archive-file-only",
            "by": ACCOUNT
        }
    });
    let bare_subject = json!({
        "id": "topic-broadcast",
        "from": ROOM,
        "message_type": "groupchat",
        "subject": "Welcome to General"
    });
    let snapshot = ingest(
        &mut store,
        json!([file_only, bare_pin, bare_subject]),
        false,
    );
    assert_index_matches_scan(&store, &snapshot);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].id, "archive-file-only");
    assert_eq!(snapshot.items[0].attachments.len(), 1);
}

#[test]
fn unstamped_mutation_arriving_before_known_author_target_is_rejected_on_flush() {
    let mut store = TimelineStore::new();
    let mut unstamped_edit = room_message("alex", "edit-early", "Tampered");
    unstamped_edit["replaces_id"] = json!("original");
    unstamped_edit["timestamp"] = json!("2026-10-31T10:05:00Z");
    let before = ingest(&mut store, json!([unstamped_edit]), false);
    assert!(before.items.is_empty());

    let mut archived_original = room_message("alex", "original", "Genuine text");
    archived_original["mam_id"] = json!("archive-original");
    archived_original["author_real_jid"] = json!("alex@example.org");
    let after = ingest(&mut store, json!([archived_original]), true);
    assert_index_matches_scan(&store, &after);
    assert_eq!(after.items.len(), 1);
    assert_eq!(after.items[0].body, "Genuine text");
    assert!(!after.items[0].edited);
}

#[test]
fn archived_rows_colliding_with_unreflected_local_echo_origin_coexist_as_stanza_rows() {
    let mut store = TimelineStore::new();
    let dm_peer = "friend@example.org";
    let origin = "shared-dm-origin";
    let _ = apply(
        &mut store,
        "timeline_local_echo",
        json!({
            "conversation_jid": dm_peer,
            "account_jid": ACCOUNT,
            "group": false,
            "own_nick": "david",
            "origin_id": origin,
            "body": "My archived direct reply",
            "timestamp_ms": 200
        }),
    );
    let archive_one = json!({
        "id": origin,
        "origin_id": origin,
        "from": ACCOUNT,
        "to": dm_peer,
        "message_type": "chat",
        "mam_id": "archive-1",
        "body": "My archived direct reply",
        "timestamp": "2026-10-31T09:00:00Z"
    });
    let archive_equal = json!({
        "id": origin,
        "origin_id": origin,
        "from": ACCOUNT,
        "to": dm_peer,
        "message_type": "chat",
        "mam_id": origin,
        "body": "My archived direct reply",
        "timestamp": "2026-10-31T09:00:05Z"
    });
    let snapshot = apply(
        &mut store,
        "timeline_ingest",
        json!({
            "conversation_jid": dm_peer,
            "account_jid": ACCOUNT,
            "group": false,
            "own_nick": "david",
            "messages": [archive_one, archive_equal],
            "archived": true,
            "complete": false,
            "received_at_ms": 9000
        }),
    );
    assert_eq!(snapshot.items.len(), 3);
    assert_eq!(
        snapshot.items.iter().filter(|item| item.local_echo).count(),
        1
    );
    let stanzas: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| !item.local_echo)
        .collect();
    assert_eq!(stanzas.len(), 2);
    assert_eq!(stanzas[0].correction_id.as_deref(), Some(origin));
    assert_eq!(stanzas[1].correction_id.as_deref(), Some(origin));
}

#[test]
fn live_reflection_after_archived_stanza_preserves_archive_and_marks_local_echo_sent() {
    let mut store = TimelineStore::new();
    let origin = "room-origin-1";
    let _ = apply(
        &mut store,
        "timeline_local_echo",
        json!({
            "conversation_jid": ROOM,
            "account_jid": ACCOUNT,
            "group": true,
            "own_nick": "david",
            "origin_id": origin,
            "body": "My room send",
            "timestamp_ms": 200
        }),
    );
    let digest = STANDARD.encode([7_u8; 32]);
    let archived = json!({
        "id": origin,
        "origin_id": origin,
        "from": format!("{ROOM}/david"),
        "message_type": "groupchat",
        "is_muc": true,
        "author_real_jid": ACCOUNT,
        "mam_id": "room-stamp",
        "body": "Archive content",
        "timestamp": "2026-10-31T09:00:00Z",
        "shared_files": [{
            "url": "https://files.example.org/archive.png",
            "name": "archive.png",
            "media_type": "image/png",
            "size": 3,
            "hashes": [{"algo": "sha-256", "value_b64": digest}],
            "disposition": "attachment"
        }]
    });
    let after_archive = ingest(&mut store, json!([archived]), true);
    assert_eq!(after_archive.items.len(), 2);

    let live_reflection = json!({
        "id": origin,
        "origin_id": origin,
        "from": format!("{ROOM}/david"),
        "message_type": "groupchat",
        "is_muc": true,
        "author_real_jid": ACCOUNT,
        "stanza_id": "room-stamp",
        "stanza_id_by": ROOM,
        "body": "My room send",
        "timestamp": "2026-10-31T09:00:00Z",
        "shared_files": [{
            "url": "https://files.example.org/live.png",
            "name": "live.png",
            "media_type": "image/png",
            "size": 3,
            "hashes": [],
            "disposition": "attachment"
        }]
    });
    let after_live = ingest(&mut store, json!([live_reflection]), false);
    assert_eq!(after_live.items.len(), 2);
    let archive_row = after_live
        .items
        .iter()
        .find(|item| !item.local_echo)
        .expect("archive row kept");
    assert_eq!(archive_row.id, "room-stamp");
    assert_eq!(
        archive_row.attachments[0].name.as_deref(),
        Some("archive.png")
    );
    let local_echo = after_live
        .items
        .iter()
        .find(|item| item.local_echo)
        .expect("local echo retained for equivalence hiding");
    assert_eq!(local_echo.delivery, "sent");
}
