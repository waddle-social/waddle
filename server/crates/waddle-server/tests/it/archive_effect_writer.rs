//! The archive-after-pin effect runs as one writer closure: one write
//! transaction at its own call site, the same MAM outcomes as the awaited
//! path, and nothing held across an await.
use std::time::Duration;

use chrono::{DateTime, Utc};
use jid::BareJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::room::{ExternalRoomEffect, RoomFenceRequirement};
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, ExternalEffect, ExternalOutcome, ImmediateSink, IngressDecision, IngressSubmission,
    PlannedEffect,
};
use waddle_server::ingress_uow::{IngressUowError, MamArchiveRepository, Settle};
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::mam::{
    store_archived_message_sync, ArchiveExpectation, ArchivedMessage, ArchivedTombstone,
};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp_core::xep0359::StanzaId;

use crate::ingress_support::IngressFixture;

const ARCHIVE_SITE: &str = "ingress/execute_archive.rs";

fn room() -> BareJid {
    "pins@muc.example.com".parse().expect("room")
}

fn stamp() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).expect("timestamp")
}

fn archived(id: &str, body: &str, at: DateTime<Utc>) -> ArchivedMessage {
    let room = room();
    let mut message = ArchivedMessage::for_test(
        "pins@muc.example.com/romeo".parse().expect("occupant"),
        room.clone().into(),
    );
    message.id = id.to_owned();
    message.timestamp = at;
    message.body = Some(body.to_owned());
    message.message_type = xmpp_parsers::message::MessageType::Groupchat;
    message.stanza_id = Some(StanzaId::new(id, room.into()));
    message
}

/// A committed plan whose one external effect archives `message` in the room
/// after its pin: the recorded system archive authority and the effect.
fn pin_archive_plan(
    fixture: &IngressFixture,
    origin: &str,
    message: &ArchivedMessage,
) -> IngressSubmission {
    use waddle_xmpp::ingress::{DigestContext, DigestInput, NormalizedTarget};
    let room = room();
    let mut submission = fixture.submission(Some(origin), "pin request");
    submission.target = NormalizedTarget::Bare(room.clone());
    submission.plan.sanitized_message.to = Some(room.clone().into());
    submission.plan.sanitized_message.type_ = xmpp_parsers::message::MessageType::Groupchat;
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![room.clone()],
            stanza_lang: None,
        },
    )
    .expect("groupchat digest");
    submission
        .plan
        .intents
        .push(IngressEffectIntent::SystemMessageArchive {
            sequence: 0,
            archive: room.clone(),
            stanza_id: StanzaId::new(&message.id, room.clone().into()),
            by: room.clone(),
            archived_at: message.timestamp,
            ordinal: None,
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::External(ExternalEffect::Room(
            ExternalRoomEffect::ArchiveAfterPin {
                room,
                message: Box::new(message.clone()),
                fence: RoomFenceRequirement::Unfenced,
            },
        ))));
    submission
}

async fn commit(fixture: &IngressFixture, message: &ArchivedMessage) -> IngressDecision {
    let submission = pin_archive_plan(fixture, "pin-archive-origin", message);
    commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("commit the pin archive plan")
}

async fn execute(fixture: &IngressFixture, decision: &IngressDecision) -> ExternalOutcome {
    let registry = ConnectionRegistry::new();
    let deps = Deps::new(&registry, "example.com");
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report.receipt_failures.is_empty());
    report.outcomes[0].1
}

/// Store `message` in the room's archive through an awaited transaction.
async fn seed(fixture: &IngressFixture, message: &ArchivedMessage, tombstone: bool) {
    let room = room();
    let mut tx = fixture.uow.begin().await.expect("seed transaction");
    MamArchiveRepository::store(&mut tx, &room, message, ArchiveExpectation::Fresh)
        .await
        .expect("seed the archive row");
    if tombstone {
        replace_with_tombstone(&mut tx, &room, &message.id).await;
    }
    tx.commit().await.expect("commit the seed");
}

async fn replace_with_tombstone(
    tx: &mut waddle_server::ingress_uow::IngressUowTransaction<'_>,
    room: &BareJid,
    id: &str,
) {
    MamArchiveRepository::replace_with_tombstone(
        tx,
        room,
        &StanzaId::new(id, room.clone().into()),
        &ArchivedTombstone {
            retraction_id: None,
            stamp: Utc::now(),
            moderation: None,
            reason: None,
            replaces_id: None,
            sender_scope: None,
        },
    )
    .await
    .expect("tombstone the row");
}

/// The one writer transaction the archive effect ran, with its outcome counts.
struct ArchiveTransaction {
    commits: u64,
    rollbacks: u64,
    statements: f64,
}

fn archive_transaction(guard: &test_support::MetricsTestGuard) -> ArchiveTransaction {
    let sites = guard.writer_sites(ARCHIVE_SITE);
    assert_eq!(
        sites.len(),
        1,
        "the effect's writer transactions are labelled with one call site: {sites:?}"
    );
    let site = sites[0].as_str();
    let count = |outcome: &str| {
        guard
            .histogram_count(
                "waddle.db.writer.hold",
                &[("site", site), ("outcome", outcome)],
            )
            .unwrap_or(0)
    };
    ArchiveTransaction {
        commits: count("commit"),
        rollbacks: count("rollback"),
        statements: guard.writer_statements(site).expect("statements"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_archive_effect_is_one_committed_write_transaction() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let message = archived("pin-archive-1", "pinned", stamp());
    let decision = commit(&fixture, &message).await;
    assert_eq!(fixture.count("mam_messages").await, 0);

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Done);

    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    let transaction = archive_transaction(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    // The entry's statements, the canonical lock and intent loads, the MAM
    // lookup, allocation and insert, the ordinal record, the settlement and its
    // receipt: every statement runs inside the one closure.
    assert_eq!(transaction.statements, 18.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_existing_identical_row_is_adopted_without_a_second_insert() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let message = archived("pin-archive-2", "pinned", stamp());
    seed(&fixture, &message, false).await;
    let decision = commit(&fixture, &message).await;

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Done);

    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    let transaction = archive_transaction(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tombstoned_archive_rolls_back_and_keeps_the_obligation() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let message = archived("pin-archive-3", "pinned", stamp());
    seed(&fixture, &message, true).await;
    let decision = commit(&fixture, &message).await;

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Failed);

    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    let transaction = archive_transaction(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contradicting_row_fails_the_effect_and_changes_nothing() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let at = stamp();
    seed(
        &fixture,
        &archived("pin-archive-4", "stored body", at),
        false,
    )
    .await;
    let decision = commit(&fixture, &archived("pin-archive-4", "different body", at)).await;

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Failed);

    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    let transaction = archive_transaction(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    fixture.close().await;
}

/// One step of the shared MAM scenario: a message and the expectation it is
/// stored under.
struct Step {
    message: ArchivedMessage,
    expectation: ArchiveExpectation,
}

fn existing(id: &str, at: DateTime<Utc>, ordinal: Option<i64>) -> ArchiveExpectation {
    ArchiveExpectation::Existing {
        stanza_id: StanzaId::new(id, room().into()),
        archived_at: at,
        ordinal: ordinal.map(|ordinal| {
            waddle_xmpp::mam::ArchiveOrdinal::from_storage(ordinal).expect("positive ordinal")
        }),
    }
}

fn with_origin(mut message: ArchivedMessage, origin: &str) -> ArchivedMessage {
    message.origin_id = Some(waddle_xmpp_core::xep0359::OriginId::new(origin));
    message
}

/// Every outcome the store can reach before a tombstone exists: a fresh
/// insert, a conflicting re-insert, an adopted row, an ordinal and a
/// projection conflict, a repair at a recorded ordinal, an allocation after
/// it and an expectation owned by another archive.
fn live_steps(at: DateTime<Utc>) -> Vec<Step> {
    let first = with_origin(archived("scenario-1", "first", at), "origin-1");
    let changed = archived("scenario-1", "changed", at);
    let repaired = archived("scenario-2", "repaired", at);
    let foreign = ArchiveExpectation::Existing {
        stanza_id: StanzaId::new(
            "scenario-1",
            "other@muc.example.com"
                .parse::<BareJid>()
                .expect("jid")
                .into(),
        ),
        archived_at: at,
        ordinal: None,
    };
    vec![
        Step {
            message: first.clone(),
            expectation: ArchiveExpectation::Fresh,
        },
        Step {
            message: first.clone(),
            expectation: ArchiveExpectation::Fresh,
        },
        Step {
            message: first.clone(),
            expectation: existing("scenario-1", at, None),
        },
        Step {
            message: first.clone(),
            expectation: existing("scenario-1", at, Some(5)),
        },
        Step {
            message: changed,
            expectation: existing("scenario-1", at, Some(1)),
        },
        Step {
            message: repaired.clone(),
            expectation: existing("scenario-2", at, Some(7)),
        },
        Step {
            message: repaired,
            expectation: existing("scenario-2", at, Some(7)),
        },
        Step {
            message: archived("scenario-3", "third", at),
            expectation: ArchiveExpectation::Fresh,
        },
        Step {
            message: first,
            expectation: foreign,
        },
    ]
}

/// What the store reached once `scenario-1` is a tombstone: the row itself and
/// another message under its origin id.
fn tombstone_steps(at: DateTime<Utc>) -> Vec<Step> {
    let first = with_origin(archived("scenario-1", "first", at), "origin-1");
    vec![
        Step {
            message: first.clone(),
            expectation: existing("scenario-1", at, None),
        },
        Step {
            message: first,
            expectation: ArchiveExpectation::Fresh,
        },
        Step {
            message: with_origin(archived("scenario-4", "retry", at), "origin-1"),
            expectation: ArchiveExpectation::Fresh,
        },
    ]
}

/// Run `steps` through the awaited repository path on one transaction.
async fn run_awaited(fixture: &IngressFixture, steps: Vec<Step>) -> Vec<String> {
    let room = room();
    let mut tx = fixture.uow.begin().await.expect("awaited transaction");
    let mut outcomes = Vec::new();
    for step in steps {
        let outcome =
            MamArchiveRepository::store(&mut tx, &room, &step.message, step.expectation).await;
        outcomes.push(format!("{outcome:?}"));
    }
    tx.commit().await.expect("commit");
    outcomes
}

/// Run `steps` through the synchronous path inside one writer closure.
async fn run_in_closure(fixture: &IngressFixture, steps: Vec<Step>) -> Vec<String> {
    fixture
        .uow
        .write_command(Duration::from_secs(1), move |write| {
            let room = room();
            let tx = write.test_transaction_mut();
            let outcomes = steps
                .into_iter()
                .map(|step| {
                    let outcome =
                        store_archived_message_sync(tx, &room, &step.message, step.expectation)
                            .map_err(IngressUowError::from);
                    format!("{outcome:?}")
                })
                .collect();
            Ok(Settle::Commit(outcomes))
        })
        .await
        .expect("closure")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_synchronous_store_reaches_the_awaited_stores_outcomes() {
    let awaited = IngressFixture::sqlite().await;
    let closure = IngressFixture::sqlite().await;
    let at = stamp();

    let before = run_awaited(&awaited, live_steps(at)).await;
    assert_eq!(run_in_closure(&closure, live_steps(at)).await, before);
    let kinds: Vec<&str> = before
        .iter()
        .map(|outcome| outcome.split(['{', '(']).next().unwrap_or(""))
        .collect();
    assert_eq!(
        kinds,
        ["Ok", "Err", "Ok", "Err", "Err", "Ok", "Ok", "Ok", "Err"]
    );
    for (outcome, expected) in before.iter().zip([
        "Inserted",
        "Conflict",
        "Existing",
        "OrdinalConflict",
        "ProjectionConflict",
        "Repaired",
        "Existing",
        "Inserted",
        "Conflict",
    ]) {
        assert!(outcome.contains(expected), "{outcome} should be {expected}");
    }

    for fixture in [&awaited, &closure] {
        let mut tx = fixture.uow.begin().await.expect("tombstone transaction");
        replace_with_tombstone(&mut tx, &room(), "scenario-1").await;
        tx.commit().await.expect("commit tombstone");
    }
    let before = run_awaited(&awaited, tombstone_steps(at)).await;
    assert_eq!(run_in_closure(&closure, tombstone_steps(at)).await, before);
    assert!(before[0].contains("TombstoneHit"), "{}", before[0]);
    assert!(before[1].contains("Conflict"), "{}", before[1]);
    assert!(before[2].contains("TombstoneHit"), "{}", before[2]);

    for table in ["mam_messages", "mam_archive_sequences"] {
        assert_eq!(awaited.count(table).await, closure.count(table).await);
    }
    awaited.close().await;
    closure.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_after_a_synchronous_store_rolls_the_row_back() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let site = waddle_db::TxSite::caller();
    let result = fixture
        .uow
        .write_command_at(site, Duration::from_secs(1), |write| {
            let room = room();
            let message = archived("rolled-back", "never kept", stamp());
            store_archived_message_sync(
                write.test_transaction_mut(),
                &room,
                &message,
                ArchiveExpectation::Fresh,
            )
            .map_err(IngressUowError::from)?;
            Err::<Settle<()>, _>(IngressUowError::EffectIntentConflict)
        })
        .await;
    assert!(matches!(result, Err(IngressUowError::EffectIntentConflict)));
    assert_eq!(fixture.count("mam_messages").await, 0);
    assert_eq!(fixture.count("mam_archive_sequences").await, 0);
    assert_eq!(guard.writer_hold_count(site.label(), "rollback").await, 1);
    fixture.close().await;
}
