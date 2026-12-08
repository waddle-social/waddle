//! The synchronous twins of the room snapshot fence and the durable effects of
//! the ingress commit (archive counters, tombstones, inbox projections) leave
//! the same outcomes and the same rows as their awaited functions, on separate
//! fresh databases, including every refusal.
#![cfg(feature = "test-support")]

use chrono::{DateTime, Utc};
use jid::{BareJid, Jid};
use uuid::Uuid;
use waddle_server::ingress::effects::room::{
    PlannedGroupchatNotificationRecovery, RoomFenceRequirement,
};
use waddle_server::ingress::{IngressSubmission, RoomExecutionPath, RoomManifestSnapshot};
use waddle_server::test_support::ingress_twins::Step;
use waddle_xmpp::inbox::storage::GroupchatNotificationRecoveryKey;
use waddle_xmpp::inbox::{ConversationKind, InboxEntry, ReadThrough};
use waddle_xmpp::ingress::{
    GroupchatNotificationRecoveryAction, GroupchatNotificationRecoveryMutation,
    InboxProjectionMutation, IngressEffectIntent,
};
use waddle_xmpp::mam::{
    ArchiveExpectation, ArchiveOrdinal, ArchivedMessage, ArchivedRichMessage, ArchivedRichPayload,
    ArchivedTombstone,
};
use waddle_xmpp::muc::durable::{
    AdminMutationId, RoomCommittedCoordinates, RoomLifecycleId, RoomRevision,
};
use waddle_xmpp::ownership::{ClaimEpoch, Entity, EntityType, NodeIdentity};
use waddle_xmpp::xep::{CallThreadDuration, CallThreadMedia};
use waddle_xmpp_core::mam::{RichMessageId, ThreadId};
use waddle_xmpp_core::xep0359::{OriginId, StanzaId};

use crate::ingress_support::IngressFixture;
use crate::ingress_twins::{digest, equivalent, key, nothing};

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("bare JID")
}

fn sql(statement: impl Into<String>) -> Step {
    Step::Sql {
        sql: statement.into(),
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("timestamp")
}

/// The statements that open the canonical message rows `keys` projections hang
/// off.
fn messages(fixture: &IngressFixture, keys: &[u128]) -> Vec<Step> {
    keys.iter()
        .map(|&n| Step::RecordMessage {
            key: key(n),
            digest: digest(fixture, &format!("origin-{n}"), &format!("body {n}")),
            envelope: None,
        })
        .collect()
}

// Room snapshot fence.

const ROOM: &str = "room@muc.example.com";

fn lifecycle() -> RoomLifecycleId {
    RoomLifecycleId::from_uuid(Uuid::from_u128(7))
}

fn coordinates(revision: i64) -> RoomCommittedCoordinates {
    RoomCommittedCoordinates {
        lifecycle: lifecycle(),
        revision: RoomRevision::from_stored(revision).expect("revision"),
    }
}

fn guarded() -> RoomFenceRequirement {
    RoomFenceRequirement::Guarded(waddle_xmpp::muc::RoomClaimFenceContext::new(
        Entity::new(EntityType::RoomActor, ROOM.to_owned()),
        NodeIdentity::local(),
        ClaimEpoch(1),
    ))
}

fn fenced(
    fixture: &IngressFixture,
    fence: RoomFenceRequirement,
    snapshot: Option<Option<RoomCommittedCoordinates>>,
) -> Vec<Step> {
    let mut submission: IngressSubmission = fixture.submission(None, "hello");
    submission.plan.room_execution = RoomExecutionPath::Local {
        room: jid(ROOM),
        client_origin: None,
        fence,
        snapshot_generation: 1,
        manifest_snapshot: snapshot.map(|coordinates| {
            Box::new(RoomManifestSnapshot {
                seats: Vec::new(),
                host_no_transport: Vec::new(),
                coordinates,
                occupancy_incarnation: AdminMutationId::generate(),
                occupants: Vec::new(),
            })
        }),
    };
    vec![Step::AssertSnapshot {
        submission: Box::new(submission),
    }]
}

fn stored_room(lifecycle: &str, revision: &str) -> impl Fn(&IngressFixture) -> Vec<Step> {
    let insert = format!(
        "INSERT INTO clustering_muc_rooms (room_jid, waddle_id, channel_id, config_json, lifecycle_id, revision) VALUES ('{ROOM}', 'waddle', 'channel', '{{}}', {lifecycle}, {revision})"
    );
    move |_| vec![sql(insert.clone())]
}

fn stale(outcome: Result<Vec<String>, String>) {
    let error = outcome.expect_err("the snapshot is stale");
    assert!(error.contains("RoomGenerationStale"), "{error}");
}

#[tokio::test]
async fn the_room_snapshot_fence_admits_only_the_stored_generation() {
    let current = format!("'{}'", lifecycle());
    let fixed = |f: &IngressFixture, fence, snapshot| fenced(f, fence, snapshot);

    // Nothing to fence: no local room path, no snapshot, or no coordinates
    // without a claim to guard.
    let none = equivalent(
        |f| {
            vec![Step::AssertSnapshot {
                submission: Box::new(f.submission(None, "hello")),
            }]
        },
        nothing,
    )
    .await
    .expect("no room path");
    assert_eq!(none, ["fenced"]);
    equivalent(|f| fixed(f, RoomFenceRequirement::Unfenced, None), nothing)
        .await
        .expect("no snapshot");
    equivalent(
        |f| fixed(f, RoomFenceRequirement::Unfenced, Some(None)),
        nothing,
    )
    .await
    .expect("no coordinates, no claim");

    // Without coordinates a guarded claim is refused before any read.
    stale(equivalent(|f| fixed(f, guarded(), Some(None)), nothing).await);

    // With coordinates the stored room must carry exactly that generation.
    equivalent(
        |f| fixed(f, guarded(), Some(Some(coordinates(2)))),
        stored_room(&current, "2"),
    )
    .await
    .expect("the stored generation");
    stale(equivalent(|f| fixed(f, guarded(), Some(Some(coordinates(2)))), nothing).await);
    stale(
        equivalent(
            |f| fixed(f, guarded(), Some(Some(coordinates(2)))),
            stored_room(&current, "3"),
        )
        .await,
    );
    stale(
        equivalent(
            |f| {
                fixed(
                    f,
                    RoomFenceRequirement::Unfenced,
                    Some(Some(coordinates(2))),
                )
            },
            stored_room(&format!("'{}'", Uuid::from_u128(8)), "2"),
        )
        .await,
    );
    stale(
        equivalent(
            |f| fixed(f, guarded(), Some(Some(coordinates(2)))),
            stored_room("NULL", "NULL"),
        )
        .await,
    );
}

// Archive counters.

fn archive() -> BareJid {
    jid("romeo@example.com")
}

fn archived(
    id: &str,
    from: &str,
    seconds: i64,
    origin: Option<&str>,
    correction_of: Option<&str>,
) -> ArchivedMessage {
    let mut message = ArchivedMessage::for_test(
        from.parse::<Jid>().expect("from"),
        "juliet@example.com".parse::<Jid>().expect("to"),
    );
    message.id = id.to_owned();
    message.timestamp = at(seconds);
    message.body = Some(format!("body of {id}"));
    message.message_type = xmpp_parsers::message::MessageType::Chat;
    message.stanza_id = Some(StanzaId::new(id, archive().into()));
    message.origin_id = origin.map(|origin| OriginId::new(origin.to_owned()));
    message.rich = correction_of.map(|replaces| ArchivedRichMessage {
        payload: Some(ArchivedRichPayload::Correction {
            replaces_id: RichMessageId::try_new(replaces).expect("replaces id"),
        }),
        ..ArchivedRichMessage::default()
    });
    message
}

fn store(message: ArchivedMessage) -> Step {
    Step::StoreArchive {
        archive: archive(),
        message: Box::new(message),
        expectation: ArchiveExpectation::Fresh,
    }
}

#[tokio::test]
async fn archive_counters_lock_in_canonical_order_before_the_first_write() {
    let outcome = equivalent(
        |_| {
            vec![
                Step::LockSequences {
                    archives: vec![
                        jid("b@example.com"),
                        jid("a@example.com"),
                        jid("b@example.com"),
                    ],
                },
                store(archived(
                    "first",
                    "romeo@example.com/phone",
                    100,
                    None,
                    None,
                )),
                Step::LockSequences {
                    archives: vec![archive()],
                },
                store(archived(
                    "second",
                    "romeo@example.com/phone",
                    101,
                    None,
                    None,
                )),
                Step::LockSequences {
                    archives: Vec::new(),
                },
            ]
        },
        nothing,
    )
    .await
    .expect("committed");
    assert!(outcome[1].contains("Inserted"), "{outcome:?}");
    assert!(outcome[3].contains("Inserted"), "{outcome:?}");
}

// Tombstones.

fn tombstone(seconds: i64) -> ArchivedTombstone {
    ArchivedTombstone {
        retraction_id: None,
        stamp: at(seconds),
        moderation: None,
        reason: None,
        replaces_id: None,
        sender_scope: None,
    }
}

fn retract(id: &str, seconds: i64) -> Step {
    Step::ReplaceWithTombstone {
        archive: archive(),
        target: StanzaId::new(id, archive().into()),
        tombstone: tombstone(seconds),
    }
}

fn thread_with_corrections(_: &IngressFixture) -> Vec<Step> {
    let phone = "romeo@example.com/phone";
    vec![
        store(archived("original", phone, 100, Some("origin-a"), None)),
        store(archived(
            "fix-by-origin",
            phone,
            101,
            None,
            Some("origin-a"),
        )),
        store(archived(
            "fix-by-wire",
            "romeo@example.com/tablet",
            102,
            None,
            Some("original"),
        )),
        store(archived(
            "other-author",
            "mercutio@example.com/phone",
            103,
            None,
            Some("origin-a"),
        )),
        store(archived(
            "unrelated",
            phone,
            104,
            None,
            Some("someone-else"),
        )),
        store(archived("plain", phone, 105, None, None)),
    ]
}

#[tokio::test]
async fn a_tombstone_replaces_the_original_and_its_live_corrections_once() {
    let outcome = equivalent(
        |_| {
            vec![
                // A target that is not archived changes nothing.
                retract("missing", 200),
                retract("original", 201),
                // An already tombstoned original keeps its first tombstone.
                retract("original", 202),
            ]
        },
        thread_with_corrections,
    )
    .await
    .expect("committed");
    assert_eq!(outcome, ["replaced", "replaced", "replaced"]);
}

#[tokio::test]
async fn a_tombstone_without_a_correction_identity_replaces_only_the_original() {
    equivalent(
        |_| vec![retract("original", 201)],
        |f| {
            let mut setup = thread_with_corrections(f);
            setup.push(sql(
                "UPDATE mam_messages SET stanza_id = NULL, origin_id = NULL WHERE id = 'original'",
            ));
            setup
        },
    )
    .await
    .expect("committed");
}

#[tokio::test]
async fn a_tombstone_refuses_a_stored_payload_it_cannot_decode() {
    let broken = |statement: &'static str| {
        move |f: &IngressFixture| {
            let mut setup = thread_with_corrections(f);
            setup.push(sql(statement));
            setup
        }
    };
    let target = equivalent(
        |_| vec![retract("original", 201)],
        broken("UPDATE mam_messages SET rich_payload = 'not json' WHERE id = 'original'"),
    )
    .await
    .expect_err("an undecodable original");
    assert!(target.contains("InvalidArchiveRichPayload"), "{target}");
    let candidate = equivalent(
        |_| vec![retract("original", 201)],
        broken(
            "UPDATE mam_messages SET rich_payload = '\"replaces_id\":\"origin-a\" broken' WHERE id = 'unrelated'",
        ),
    )
    .await
    .expect_err("an undecodable correction candidate");
    assert!(
        candidate.contains("InvalidArchiveRichPayload"),
        "{candidate}"
    );
}

// Inbox projections.

fn direct_entry(partner: &str, stanza: &str, updated: i64) -> InboxEntry {
    InboxEntry::new(jid(partner), ConversationKind::Direct, stanza, updated)
}

fn apply(n: u128, entry: InboxEntry, increment_unread: bool) -> Step {
    Step::ApplyInbox {
        key: key(n),
        owner: jid("romeo@example.com"),
        entry: Box::new(entry),
        increment_unread,
    }
}

#[tokio::test]
async fn an_inbox_projection_applies_once_per_message_and_replays_the_stored_row() {
    let outcome = equivalent(
        |_| {
            vec![
                apply(1, direct_entry("juliet@example.com", "s1", 10), true),
                // A retry of the same message returns the row without a second increment.
                apply(1, direct_entry("juliet@example.com", "s1", 10), true),
                apply(2, direct_entry("juliet@example.com", "s2", 20), true),
                // A thread keeps its own row; an empty thread id is the channel row.
                apply(
                    3,
                    direct_entry("juliet@example.com", "s3", 30).with_thread("thread-1"),
                    true,
                ),
                apply(
                    4,
                    direct_entry("juliet@example.com", "s4", 40).with_thread(""),
                    false,
                ),
            ]
        },
        |f| messages(f, &[1, 2, 3, 4]),
    )
    .await
    .expect("committed");
    assert_eq!(outcome.len(), 5);
    assert_eq!(outcome[0], outcome[1]);
}

#[tokio::test]
async fn an_inbox_projection_refuses_a_missing_message_and_a_blank_thread() {
    let missing = equivalent(
        |_| vec![apply(1, direct_entry("juliet@example.com", "s1", 10), true)],
        nothing,
    )
    .await
    .expect_err("no canonical message");
    assert!(missing.contains("ProjectionMessageMissing"), "{missing}");
    let blank = equivalent(
        |_| {
            vec![apply(
                1,
                direct_entry("juliet@example.com", "s1", 10).with_thread("  "),
                true,
            )]
        },
        |f| messages(f, &[1]),
    )
    .await
    .expect_err("a blank thread id");
    assert!(blank.contains("InvalidProjectionThread"), "{blank}");
}

fn recovery(stanza: &str, seconds: i64) -> PlannedGroupchatNotificationRecovery {
    PlannedGroupchatNotificationRecovery {
        key: GroupchatNotificationRecoveryKey {
            recipient: jid("romeo@example.com"),
            room: jid(ROOM),
            thread_id: None,
            archive_stanza_id: StanzaId::new(stanza, jid(ROOM).into()),
        },
        sender_jid: "juliet@example.com/phone".parse().expect("sender"),
        is_live_occupant: true,
        room_members_only: false,
        sender_can_broadcast_channel_mention: true,
        created_at_ms: seconds * 1000,
    }
}

fn room_entry(stanza: &str, updated: i64) -> InboxEntry {
    InboxEntry::new(jid(ROOM), ConversationKind::MucRoom, stanza, updated)
}

fn apply_with_recovery(n: u128, stanza: &str, seconds: i64) -> Step {
    Step::ApplyInboxWithRecovery {
        key: key(n),
        owner: jid("romeo@example.com"),
        entry: Box::new(room_entry(stanza, seconds)),
        increment_unread: true,
        recovery: Box::new(recovery(stanza, seconds)),
    }
}

#[tokio::test]
async fn a_groupchat_projection_records_its_notification_recovery_with_the_row() {
    equivalent(
        |_| {
            vec![
                apply_with_recovery(1, "g1", 10),
                // The retry replays the row and refreshes the recovery item.
                apply_with_recovery(1, "g1", 11),
                apply_with_recovery(2, "g2", 20),
            ]
        },
        |f| messages(f, &[1, 2]),
    )
    .await
    .expect("committed");
    let refused = equivalent(|_| vec![apply_with_recovery(1, "g1", 10)], nothing)
        .await
        .expect_err("no canonical message");
    assert!(refused.contains("ProjectionMessageMissing"), "{refused}");
}

fn mark_read(n: u128, channel: &str, thread: Option<&str>, ordinal: i64, cleared: u32) -> Step {
    Step::MarkInboxRead {
        key: key(n),
        owner: jid("romeo@example.com"),
        channel: jid(channel),
        thread: thread.map(|thread| ThreadId::try_new(thread).expect("thread")),
        through: ReadThrough {
            ordinal: ArchiveOrdinal::from_storage(ordinal).expect("ordinal"),
            unread_cleared: cleared,
        },
    }
}

#[tokio::test]
async fn a_read_marker_moves_the_cursor_forward_once_per_message() {
    let outcome = equivalent(
        |_| {
            vec![
                mark_read(3, "juliet@example.com", None, 5, 2),
                // A retry of the same marker returns the current row.
                mark_read(3, "juliet@example.com", None, 5, 2),
                // A marker that is not ahead of the cursor changes nothing.
                mark_read(4, "juliet@example.com", None, 4, 1),
                // A marker for a row that does not exist answers none.
                mark_read(5, "mercutio@example.com", None, 9, 1),
                mark_read(6, "juliet@example.com", Some("thread-1"), 7, 1),
            ]
        },
        |f| {
            let mut setup = messages(f, &[1, 2, 3, 4, 5, 6]);
            setup.push(apply(1, direct_entry("juliet@example.com", "s1", 10), true));
            setup.push(apply(2, direct_entry("juliet@example.com", "s2", 20), true));
            setup.push(apply(
                1,
                direct_entry("juliet@example.com", "s3", 30).with_thread("thread-1"),
                true,
            ));
            setup
        },
    )
    .await
    .expect("committed");
    assert_eq!(outcome[0], outcome[1]);
    assert!(
        outcome[2].contains("Some") || outcome[2].contains("None"),
        "{outcome:?}"
    );
    assert_eq!(outcome[3], "None");
}

fn call_thread(mutation: InboxProjectionMutation, n: u128) -> Step {
    Step::ApplyCallThread {
        key: key(n),
        owner: jid("romeo@example.com"),
        mutation: Box::new(mutation),
    }
}

#[tokio::test]
async fn call_thread_projections_anchor_end_and_refuse_other_mutations() {
    let peer = jid("juliet@example.com");
    let thread = ThreadId::try_new("call-1").expect("thread");
    let anchor = InboxProjectionMutation::DirectCallThreadAnchor {
        peer: peer.clone(),
        thread_id: thread.clone(),
        archive_stanza_id: StanzaId::new("call-stanza", jid("romeo@example.com").into()),
        media: CallThreadMedia::audio_only(),
        last_updated: 50,
    };
    let ended = InboxProjectionMutation::DirectCallThreadEnded {
        peer: peer.clone(),
        thread_id: thread,
        ended: at(120),
        duration: CallThreadDuration::parse("PT1M10S").expect("duration"),
    };
    let outcome = equivalent(
        |_| {
            vec![
                // Ending a call that was never anchored changes no row.
                call_thread(ended.clone(), 1),
                call_thread(anchor.clone(), 1),
                call_thread(anchor.clone(), 1),
                call_thread(ended.clone(), 1),
            ]
        },
        |f| messages(f, &[1]),
    )
    .await
    .expect("committed");
    assert_eq!(outcome, ["applied"; 4]);
    let unsupported = equivalent(
        |_| {
            vec![call_thread(
                InboxProjectionMutation::GroupchatChannelRead { room: jid(ROOM) },
                1,
            )]
        },
        |f| messages(f, &[1]),
    )
    .await
    .expect_err("not a call-thread mutation");
    assert!(
        unsupported.contains("UnsupportedInboxProjection"),
        "{unsupported}"
    );
}

// Notification recovery receipts.

fn recovery_intent(
    stanza: &str,
    action: GroupchatNotificationRecoveryAction,
) -> IngressEffectIntent {
    let planned = recovery(stanza, 10);
    IngressEffectIntent::GroupchatNotificationRecovery {
        mutation: GroupchatNotificationRecoveryMutation {
            recipient: planned.key.recipient,
            room: planned.key.room,
            thread_id: None,
            archive_stanza_id: planned.key.archive_stanza_id,
            sender: planned.sender_jid,
            is_live_occupant: planned.is_live_occupant,
            room_members_only: planned.room_members_only,
            sender_can_broadcast_channel_mention: planned.sender_can_broadcast_channel_mention,
            created_at_ms: planned.created_at_ms,
            action,
        },
    }
}

#[tokio::test]
async fn a_recovery_is_complete_only_when_its_completion_receipt_exists() {
    use GroupchatNotificationRecoveryAction::{Completed, DeferredPolicy, Recorded};
    let completed = recovery_intent("g1", Completed);
    let deferred = recovery_intent("g1", DeferredPolicy);
    let recorded = recovery_intent("g1", Recorded);
    let elsewhere = recovery_intent("g2", Completed);
    let check = |recorded: Vec<IngressEffectIntent>| Step::RecoveryCompleted {
        key: key(1),
        recovery: Box::new(recovery("g1", 10)),
        recorded,
    };
    let outcome = equivalent(
        |_| {
            vec![
                // Nothing recorded, then intents that do not settle this recovery.
                check(Vec::new()),
                check(vec![recorded.clone(), elsewhere.clone()]),
                // Settling intents without a receipt yet.
                check(vec![completed.clone()]),
                Step::RecordReceipt {
                    key: key(1),
                    intent: deferred.clone(),
                },
                check(vec![completed.clone(), deferred.clone()]),
            ]
        },
        |f| {
            let mut setup = messages(f, &[1]);
            setup.push(Step::Reconcile {
                key: key(1),
                planned: vec![completed.clone(), deferred.clone()],
                existing_authority: false,
            });
            setup
        },
    )
    .await
    .expect("committed");
    assert_eq!(outcome, ["false", "false", "false", "receipted", "true"]);
}
