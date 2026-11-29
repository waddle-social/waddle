//! XEP-0313 archive identity at the ingress transaction and MAM wire boundaries.
#[path = "ingress_cases/archive_dispatch.rs"]
mod archive_dispatch;
#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;
#[path = "ingress_support.rs"]
pub mod ingress_support;

use std::time::Duration;

use chrono::{DateTime, Utc};
use ingress_support::IngressFixture;
use jid::BareJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::direct::DurableDirectEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{
    DurableEffect, IngressDecisionClass, IngressSubmission, PlannedEffect,
};
use waddle_server::ingress_substrate::{
    gc_expired_aliases, AliasGcBudget, AliasGcProgress, ALIAS_RETENTION,
};
use waddle_server::ingress_uow::{EffectIntentRepository, MamArchiveRepository, ReconcileVerdict};
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::mam::{
    build_result_messages, ArchiveExpectation, ArchiveOrdinal, ArchivedMessage, ArchivedTombstone,
    MamArchiveKind, MamQuery, MamStorage, SqlxMamStorage, MAM_NS,
};
use waddle_xmpp_core::xep0359::StanzaId;

fn plan(
    fixture: &IngressFixture,
    origin: &str,
    id: &str,
    stamp: DateTime<Utc>,
) -> IngressSubmission {
    let mut submission = fixture.submission(Some(origin), "archive body");
    add_archive(&mut submission, fixture.principal.bare_jid(), id, stamp);
    submission
}

fn add_archive(
    submission: &mut IngressSubmission,
    archive: &BareJid,
    id: &str,
    stamp: DateTime<Utc>,
) {
    let stanza_id = StanzaId::new(id, archive.clone().into());
    let mut message = ArchivedMessage::for_test(
        submission.sender.clone().into(),
        submission
            .plan
            .sanitized_message
            .to
            .clone()
            .expect("target"),
    );
    message.id = id.to_owned();
    message.timestamp = stamp;
    message.body = Some("archive body".to_owned());
    message.message_type = xmpp_parsers::message::MessageType::Chat;
    message.stanza_id = Some(stanza_id.clone());
    message.origin_id = submission.digest_input.origin().cloned();
    submission
        .plan
        .intents
        .push(IngressEffectIntent::ArchiveAuthoritative {
            archive: archive.clone(),
            stanza_id,
            by: archive.clone(),
            archived_at: stamp,
            ordinal: None,
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::Durable(DurableEffect::Direct(
            DurableDirectEffect::ArchiveDirect {
                archive: archive.clone(),
                message: Box::new(message),
                archive_expectation: ArchiveExpectation::Fresh,
            },
        ))));
}

/// Assert the actual MAM result builder's wire UID and forwarded payload against queried rows.
async fn query_wire(fixture: &IngressFixture, archive: &BareJid) -> Vec<ArchivedMessage> {
    let store = SqlxMamStorage::open(fixture.db.database_url())
        .await
        .expect("MAM reader");
    let result = store
        .query_messages(archive, MamArchiveKind::Personal, &MamQuery::default())
        .await
        .expect("MAM query");
    let frames = build_result_messages(
        "authority-query",
        &archive.clone().into(),
        &fixture.principal.bare_jid().clone().into(),
        &result.messages,
    );
    assert_eq!(frames.len(), result.messages.len());
    for (frame, row) in frames.into_iter().zip(&result.messages) {
        let xml: minidom::Element = frame.into();
        let result = xml.get_child("result", MAM_NS).expect("MAM result on wire");
        assert_eq!(result.attr("id"), Some(row.id.as_str()));
        let forwarded = result
            .get_child("forwarded", xmpp_parsers::ns::FORWARD)
            .expect("forwarded message");
        let inner = forwarded
            .get_child("message", xmpp_parsers::ns::JABBER_CLIENT)
            .expect("inner stanza");
        assert_eq!(
            inner
                .get_child("body", xmpp_parsers::ns::JABBER_CLIENT)
                .map(minidom::Element::text),
            row.body.clone()
        );
    }
    result.messages
}

/// XEP-0313 §5.1.3 and §6.3: retries and missing-row repair retain archive identity.
async fn identity_repair_tombstone(fixture: IngressFixture) {
    let archive = fixture.principal.bare_jid().clone();
    let stamp = Utc::now() - chrono::Duration::minutes(2);
    let original = plan(&fixture, "archive-a", "archive-a-id", stamp);
    let inserted = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("inserted");
    assert_eq!(inserted.class, IngressDecisionClass::Accepted);
    let existing = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("existing");
    assert_eq!(existing.archive_ids, inserted.archive_ids);
    assert_eq!(existing.verdict, Some(ReconcileVerdict::Consistent));
    assert_recorded_ordinal(&fixture, inserted.message_key.expect("key"), "archive-a-id").await;
    commit_submission(
        &fixture.uow,
        &plan(
            &fixture,
            "archive-b",
            "archive-b-id",
            stamp + chrono::Duration::seconds(10),
        ),
        5,
    )
    .await
    .expect("later message");
    let before = query_wire(&fixture, &archive).await;
    fixture
        .execute(
            "DELETE FROM mam_messages WHERE id = ?",
            waddle_server::db_params!["archive-a-id".to_owned()],
        )
        .await;
    let repaired = commit_submission(
        &fixture.uow,
        &plan(&fixture, "archive-a", "discarded-retry-id", Utc::now()),
        5,
    )
    .await
    .expect("repair");
    assert_eq!(repaired.archive_ids, inserted.archive_ids);
    let after = query_wire(&fixture, &archive).await;
    assert_eq!(repaired.verdict, Some(ReconcileVerdict::Consistent));
    assert_eq!(
        after
            .iter()
            .map(|row| (&row.id, row.timestamp))
            .collect::<Vec<_>>(),
        before
            .iter()
            .map(|row| (&row.id, row.timestamp))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        after.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
        before.iter().map(|row| row.ordinal).collect::<Vec<_>>()
    );
    assert_eq!(fixture.count("ingress_messages").await, 2);
    let mut tx = fixture.uow.begin().await.expect("tombstone transaction");
    MamArchiveRepository::replace_with_tombstone(
        &mut tx,
        &archive,
        &StanzaId::new("archive-a-id", archive.clone().into()),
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
    .expect("retract");
    tx.commit().await.expect("commit tombstone");
    let swallowed = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("tombstone retry");
    assert_eq!(swallowed.archive_ids, inserted.archive_ids);
    let rows = query_wire(&fixture, &archive).await;
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .find(|row| row.id == "archive-a-id")
        .expect("tombstone row")
        .body
        .is_none());
    assert_eq!(
        fixture
            .optional_text("SELECT body FROM mam_messages WHERE id = 'archive-a-id'")
            .await,
        None
    );
    assert_eq!(fixture.count("mam_messages").await, 2);
    fixture.close().await;
}

async fn assert_recorded_ordinal(
    fixture: &IngressFixture,
    key: waddle_xmpp::ingress::MessageKey,
    id: &str,
) {
    let mut tx = fixture.uow.begin().await.expect("read recorded ordinal");
    let intents = EffectIntentRepository::load(&mut tx, key)
        .await
        .expect("intents");
    tx.commit().await.expect("close intent read");
    let ordinal = intents
        .iter()
        .find_map(|intent| match intent {
            IngressEffectIntent::ArchiveAuthoritative {
                stanza_id, ordinal, ..
            } if stanza_id.id == id => *ordinal,
            _ => None,
        })
        .expect("committed archive ordinal");
    let conn = fixture.db.guard().await.expect("archive connection");
    let mut rows = conn
        .query(
            "SELECT archive_seq FROM mam_messages WHERE id = ?",
            waddle_server::db_params![id.to_owned()],
        )
        .await
        .expect("stored sequence");
    let stored: i64 = rows
        .next()
        .await
        .expect("row")
        .expect("archive row")
        .get(0)
        .expect("sequence");
    assert_eq!(
        ordinal,
        ArchiveOrdinal::from_storage(stored).expect("positive sequence")
    );
}

async fn ordinal_mismatch(fixture: IngressFixture) {
    let original = plan(
        &fixture,
        "ordinal-conflict",
        "ordinal-conflict-id",
        Utc::now(),
    );
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("first commit");
    assert_recorded_ordinal(
        &fixture,
        first.message_key.expect("key"),
        "ordinal-conflict-id",
    )
    .await;
    fixture
        .execute(
            "UPDATE mam_messages SET archive_seq = archive_seq + 10 WHERE id = ?",
            waddle_server::db_params!["ordinal-conflict-id".to_owned()],
        )
        .await;
    let counts = (
        fixture.count("ingress_messages").await,
        fixture.count("ingress_effect_intents").await,
        fixture.count("ingress_effect_receipts").await,
        fixture.count("mam_messages").await,
    );
    let failure = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect_err("ordinal contradiction");
    assert_eq!(failure.class(), IngressDecisionClass::IntentContradiction);
    assert!(!failure.class().advances());
    assert_eq!(
        counts,
        (
            fixture.count("ingress_messages").await,
            fixture.count("ingress_effect_intents").await,
            fixture.count("ingress_effect_receipts").await,
            fixture.count("mam_messages").await,
        )
    );
    assert_eq!(
        query_wire(&fixture, fixture.principal.bare_jid()).await[0].ordinal,
        Some(ArchiveOrdinal::from_storage(11).expect("changed ordinal"))
    );
    fixture.close().await;
}

/// Counter locks are taken in canonical archive order regardless of plan order,
/// a zero-valued lock row yields ordinal 1 on the first allocation, and a
/// contended counter surfaces as the bounded Phase B `Timeout`, not a storage
/// fault.
async fn counter_lock_order_and_contention(fixture: IngressFixture) {
    let first: BareJid = "aaa@example.com".parse().expect("first archive");
    let second: BareJid = "zzz@example.com".parse().expect("second archive");
    let started = tokio::sync::Notify::new();
    let forward = async {
        let mut tx = fixture.uow.begin().await.expect("forward transaction");
        MamArchiveRepository::lock_sequences(&mut tx, std::slice::from_ref(&first))
            .await
            .expect("lock first");
        started.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        MamArchiveRepository::lock_sequences(&mut tx, std::slice::from_ref(&second))
            .await
            .expect("lock second while the reverse transaction waits on the first");
        tx.commit().await.expect("forward commit");
    };
    let reverse = async {
        started.notified().await;
        let mut tx = fixture.uow.begin().await.expect("reverse transaction");
        // Plan order says second-then-first; the repository locks first-then-second.
        MamArchiveRepository::lock_sequences(&mut tx, &[second.clone(), first.clone()])
            .await
            .expect("reverse order queues instead of deadlocking");
        tx.commit().await.expect("reverse commit");
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(forward, reverse);
    })
    .await
    .expect("both transactions complete");
    assert_eq!(
        fixture
            .count("mam_archive_sequences WHERE next_seq = 0")
            .await,
        2,
        "locking creates zero-valued counter rows without allocating"
    );

    let message = ArchivedMessage::for_test(
        fixture.principal.bare_jid().clone().into(),
        first.clone().into(),
    );
    let mut tx = fixture.uow.begin().await.expect("allocate after lock row");
    let outcome = MamArchiveRepository::store(&mut tx, &first, &message, ArchiveExpectation::Fresh)
        .await
        .expect("first allocation");
    tx.commit().await.expect("commit first allocation");
    assert!(matches!(
        outcome,
        waddle_xmpp::mam::MamTxStoreOutcome::Inserted { ordinal, .. }
            if ordinal == ArchiveOrdinal::FIRST
    ));

    let holder = fixture.uow.begin().await.expect("holding transaction");
    let mut holder = holder;
    MamArchiveRepository::lock_sequences(&mut holder, std::slice::from_ref(&second))
        .await
        .expect("hold the second counter");
    let contended = async {
        let mut tx = fixture
            .uow
            .begin_with_timeouts(Duration::from_millis(50), Duration::from_millis(250))
            .await?;
        let message = ArchivedMessage::for_test(
            fixture.principal.bare_jid().clone().into(),
            second.clone().into(),
        );
        MamArchiveRepository::store(&mut tx, &second, &message, ArchiveExpectation::Fresh).await
    }
    .await;
    assert!(
        matches!(
            contended,
            Err(waddle_server::ingress_uow::IngressUowError::Timeout)
        ),
        "contended counter is a bounded timeout, got {contended:?}"
    );
    drop(holder);
    fixture.close().await;
}

/// XEP-0313 §4.1 and §6.3: personal archives assign independently scoped UIDs.
async fn distinct_archives(fixture: IngressFixture) {
    let sender = fixture.principal.bare_jid().clone();
    let recipient: BareJid = "juliet@example.com".parse().expect("recipient");
    let stamp = Utc::now();
    let mut submission = plan(&fixture, "two-archives", "sender-id", stamp);
    add_archive(&mut submission, &recipient, "recipient-id", stamp);
    let committed = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("headless archives");
    assert_eq!(committed.archive_ids.len(), 2);
    let sender_rows = query_wire(&fixture, &sender).await;
    let recipient_rows = query_wire(&fixture, &recipient).await;
    assert_eq!(sender_rows[0].id, "sender-id");
    assert_eq!(recipient_rows[0].id, "recipient-id");
    assert_eq!(sender_rows[0].body, recipient_rows[0].body);
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 2);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 2);
    fixture.close().await;
}

/// XEP-0313 §5.1.3: reconciliation preserves assigned identity while repairing omitted intents.
async fn reconciliation(fixture: IngressFixture) {
    use waddle_xmpp::ingress::EffectMessageIdentity;
    let original = plan(&fixture, "reconcile", "recorded-id", Utc::now());
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("first");
    assert_eq!(first.verdict, Some(ReconcileVerdict::FirstCommit));
    let consistent = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("consistent");
    assert_eq!(consistent.verdict, Some(ReconcileVerdict::Consistent));
    let mut repaired_plan = original.clone();
    repaired_plan
        .plan
        .intents
        .push(IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: "juliet@example.com".parse().expect("recipient"),
            fanout: vec!["juliet@example.com/phone".parse().expect("phone")],
            route_identity: EffectMessageIdentity::capture_ordinal(0),
        });
    let repaired = commit_submission(&fixture.uow, &repaired_plan, 5)
        .await
        .expect("repaired");
    assert_eq!(repaired.class, IngressDecisionClass::ExistingRepaired);
    assert!(
        matches!(&repaired.verdict, Some(ReconcileVerdict::Repaired { inserted }) if inserted.len() == 1)
    );
    let mut divergent_plan = repaired_plan;
    if let IngressEffectIntent::RouteDirect { fanout, .. } = &mut divergent_plan.plan.intents[1] {
        *fanout = vec!["juliet@example.com/laptop".parse().expect("laptop")];
    }
    let divergent = commit_submission(&fixture.uow, &divergent_plan, 5)
        .await
        .expect("recorded audience wins");
    assert_eq!(divergent.class, IngressDecisionClass::ExistingDivergent);
    assert!(
        matches!(&divergent.verdict, Some(ReconcileVerdict::Divergent { kinds }) if kinds.len() == 1)
    );
    let mut tx = fixture.uow.begin().await.expect("read recorded audience");
    let recorded = waddle_server::ingress_uow::EffectIntentRepository::load(
        &mut tx,
        first.message_key.expect("key"),
    )
    .await
    .expect("recorded intents");
    assert!(recorded.iter().any(|intent| matches!(intent, IngressEffectIntent::RouteDirect { fanout, .. } if fanout == &vec!["juliet@example.com/phone".parse::<jid::FullJid>().expect("phone")])));
    tx.commit().await.expect("close recorded audience read");

    let mut contradiction = plan(&fixture, "contradiction", "contradiction-id", Utc::now());
    let mut contradictory_id = contradiction.plan.intents[0].clone();
    if let IngressEffectIntent::ArchiveAuthoritative { stanza_id, .. } = &mut contradictory_id {
        stanza_id.id = "other-id".to_owned();
    }
    contradiction.plan.intents.push(contradictory_id);
    let failure = commit_submission(&fixture.uow, &contradiction, 5)
        .await
        .expect_err("immutable contradiction rolls back");
    assert_eq!(failure.class(), IngressDecisionClass::IntentContradiction);
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("ingress_effect_intents").await, 2);
    let rows = query_wire(&fixture, fixture.principal.bare_jid()).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "recorded-id");
    fixture.close().await;
}

/// XEP-0313 §6.3: durable archive identity outlives incomplete delivery and canonical retention.
async fn receipts_retention(fixture: IngressFixture) {
    use waddle_server::ingress::execute::{execute_effects, terminalize_if_complete};
    use waddle_server::ingress::{Deps, ExternalEffect, ImmediateSink};
    use waddle_xmpp::ingress::FrozenStanzaError;
    use waddle_xmpp::registry::ConnectionRegistry;
    use waddle_xmpp::Stanza;
    use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};
    let mut submission = plan(
        &fixture,
        "receipt-origin",
        "retained-archive-id",
        Utc::now(),
    );
    let error = StanzaError::new(
        ErrorType::Cancel,
        DefinedCondition::NotAcceptable,
        "en",
        "reply",
    );
    let mut reply = submission.plan.sanitized_message.clone();
    reply.type_ = xmpp_parsers::message::MessageType::Error;
    reply.to = reply.from.take();
    reply.payloads.push(error.clone().into());
    submission
        .plan
        .intents
        .push(IngressEffectIntent::ErrorReply {
            recipient: submission.sender.clone(),
            error: FrozenStanzaError::from_xmpp(&error).expect("typed error"),
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::External(ExternalEffect::Frame(
            Box::new(Stanza::Message(reply)),
        ))));
    let decision = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("commit");
    let key = decision.message_key.expect("key");
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert!(!terminalize_if_complete(
        &fixture.uow,
        key,
        waddle_xmpp::telemetry::attributes::IngressEffectExecutionPhase::Live
    )
    .await
    .expect("partial"));
    assert_eq!(
        collect(
            &fixture,
            Utc::now() + ALIAS_RETENTION + chrono::Duration::days(1)
        )
        .await,
        0
    );
    let registry = ConnectionRegistry::new();
    let deps = Deps::new(&registry, "example.com");
    let mut report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(report.frame_obligations.len(), 1);
    let Stanza::Message(frame) = &report.frame_obligations[0].frames[0].stanza else {
        panic!("reply frame");
    };
    let xml: minidom::Element = frame.clone().into();
    assert!(xml
        .get_child("error", xmpp_parsers::ns::JABBER_CLIENT)
        .expect("wire error")
        .get_child("not-acceptable", xmpp_parsers::ns::XMPP_STANZAS)
        .is_some());
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        0
    );
    assert!(report
        .complete_frame_obligations(&fixture.uow, &fixture.db, Duration::from_secs(5))
        .await
        .expect("frame written"));
    assert_eq!(fixture.count("ingress_effect_receipts").await, 2);
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        1
    );
    assert_eq!(collect(&fixture, Utc::now()).await, 0);
    assert_eq!(
        collect(
            &fixture,
            Utc::now() + ALIAS_RETENTION + chrono::Duration::days(1)
        )
        .await,
        1
    );
    assert_eq!(fixture.count("ingress_messages").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert_eq!(
        query_wire(&fixture, fixture.principal.bare_jid()).await[0].id,
        "retained-archive-id"
    );
    fixture.close().await;
}

async fn collect(fixture: &IngressFixture, now: DateTime<Utc>) -> usize {
    gc_expired_aliases(
        &fixture.db,
        now,
        AliasGcBudget {
            deadline: tokio::time::Instant::now() + Duration::from_secs(10),
            lock_timeout: Duration::from_millis(100),
            statement_timeout: Duration::from_secs(1),
            scan_timeout: Duration::from_secs(1),
            progress: AliasGcProgress::default(),
        },
    )
    .await
    .expect("GC")
    .deleted_messages
}

macro_rules! backend_tests {
    ($sqlite:ident, $postgres:ident, $case:ident) => {
        #[tokio::test]
        async fn $sqlite() {
            $case(IngressFixture::sqlite().await).await;
        }
        #[tokio::test]
        async fn $postgres() {
            if let Some(fixture) = IngressFixture::postgres(stringify!($case)).await {
                $case(fixture).await;
            }
        }
    };
}
backend_tests!(
    identity_repair_tombstone_sqlite,
    identity_repair_tombstone_postgres,
    identity_repair_tombstone
);
backend_tests!(
    distinct_archives_sqlite,
    distinct_archives_postgres,
    distinct_archives
);
backend_tests!(
    reconciliation_sqlite,
    reconciliation_postgres,
    reconciliation
);
backend_tests!(
    receipts_retention_sqlite,
    receipts_retention_postgres,
    receipts_retention
);

/// XEP-0313 §3.2 archive order: replaying A after B cannot rewind the inbox's archive reference.
#[cfg(feature = "test-support")]
async fn monotonic_inbox(fixture: IngressFixture) {
    use waddle_server::ingress::effects::direct::ExternalDirectEffect;
    use waddle_server::ingress::effects::ProjectionRef;
    use waddle_server::ingress::ExternalEffect;
    use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
    use waddle_xmpp::ingress::InboxProjectionMutation;
    let stamp = Utc::now() - chrono::Duration::minutes(1);
    let projection = ProjectionRef(1);
    let make = |origin, id, stamp: DateTime<Utc>| {
        let mut submission = plan(&fixture, origin, id, stamp);
        let owner = fixture.principal.bare_jid().clone();
        let entry = InboxEntry::new(
            "juliet@example.com".parse().expect("peer"),
            ConversationKind::Direct,
            id,
            stamp.timestamp(),
        );
        submission
            .plan
            .intents
            .push(IngressEffectIntent::InboxProject {
                owner: owner.clone(),
                mutation: InboxProjectionMutation::Direct {
                    entry: entry.clone(),
                    increment_unread: true,
                },
            });
        submission
            .plan
            .plan
            .push(PlannedEffect::new(Effect::Durable(DurableEffect::Direct(
                DurableDirectEffect::ProjectInbox {
                    owner: owner.clone(),
                    entry: Box::new(entry),
                    increment_unread: true,
                },
            ))));
        submission
            .plan
            .plan
            .push(PlannedEffect::new(Effect::External(
                ExternalEffect::Direct(ExternalDirectEffect::PushInboxUpdate {
                    owner,
                    projection,
                    receipt: None,
                }),
            )));
        submission
    };
    let a = make("inbox-a", "inbox-a-id", stamp);
    commit_submission(&fixture.uow, &a, 5).await.expect("A");
    let b = commit_submission(
        &fixture.uow,
        &make(
            "inbox-b",
            "inbox-b-id",
            stamp + chrono::Duration::seconds(10),
        ),
        5,
    )
    .await
    .expect("B");
    let retry = commit_submission(&fixture.uow, &a, 5)
        .await
        .expect("retry A");
    assert_eq!(
        retry.applied_durable.inbox(projection),
        b.applied_durable.inbox(projection)
    );
    assert_eq!(
        retry
            .applied_durable
            .inbox(projection)
            .expect("projection")
            .unread,
        2
    );
    assert_eq!(fixture.count("ingress_deliveries").await, 2);
    assert_eq!(fixture.count("mam_messages").await, 2);
    assert_eq!(fixture.count("inbox_entries WHERE unread = 2").await, 1);
    assert_eq!(
        fixture
            .optional_text("SELECT last_stanza_id FROM inbox_entries")
            .await,
        Some(
            b.applied_durable
                .inbox(projection)
                .expect("B projection")
                .last_stanza_id
                .clone()
        )
    );
    assert_inbox_wire(&fixture, &retry).await;
    fixture.close().await;
}

#[cfg(feature = "test-support")]
async fn assert_inbox_wire(
    fixture: &IngressFixture,
    decision: &waddle_server::ingress::IngressDecision,
) {
    use std::sync::Arc;
    use waddle_server::db::{DatabaseConfig, DatabasePool, PoolConfig};
    use waddle_server::ingress::execute::execute_effects;
    use waddle_server::ingress::{ImmediateSink, RecoveryEnvironment};
    use waddle_server::test_support::{bind_live_resource, websocket_state_with_ingress};
    use waddle_xmpp::xep::xep0430::{parse_inbox_entry_with_metadata, NS_INBOX, NS_WADDLE_INBOX};
    use waddle_xmpp::Stanza;
    let pool = Arc::new(
        DatabasePool::try_new(
            DatabaseConfig::new(fixture.db.driver(), fixture.db.database_url()),
            PoolConfig,
        )
        .await
        .expect("shared database pool"),
    );
    let authority = Arc::new(fixture.authority().await);
    let state = websocket_state_with_ingress(pool, authority.clone()).await;
    let resource = fixture
        .principal
        .bare_jid()
        .with_resource_str("phone")
        .expect("resource");
    let mut receiver = bind_live_resource(&state, &resource, 4).await;
    execute_effects(
        &fixture.uow,
        &fixture.db,
        decision,
        &ImmediateSink,
        &state.recovery_deps(),
        Duration::from_secs(5),
    )
    .await;
    let Stanza::Message(message) = receiver.try_recv().expect("wire push").stanza else {
        panic!("message");
    };
    let push = message
        .payloads
        .iter()
        .find(|payload| payload.is("push", NS_WADDLE_INBOX))
        .expect("push");
    let entry = parse_inbox_entry_with_metadata(
        push.get_child("entry", NS_INBOX).expect("entry"),
        push.get_child("metadata", NS_WADDLE_INBOX),
    )
    .expect("decode push");
    assert_eq!(entry.unread, 2);
    assert_eq!(
        &entry,
        decision
            .applied_durable
            .inbox(waddle_server::ingress::effects::ProjectionRef(1))
            .expect("committed projection")
    );
    assert!(receiver.try_recv().is_err());
    assert!(authority.drain_and_join(Duration::from_secs(5)).await);
}
// The inbox wire check binds through the public in-process fixture.
#[cfg(feature = "test-support")]
backend_tests!(
    monotonic_inbox_sqlite,
    monotonic_inbox_postgres,
    monotonic_inbox
);

backend_tests!(
    ordinal_mismatch_sqlite,
    ordinal_mismatch_postgres,
    ordinal_mismatch
);

backend_tests!(
    counter_lock_order_and_contention_sqlite,
    counter_lock_order_and_contention_postgres,
    counter_lock_order_and_contention
);

/// A contradictory archive row cannot become durable completion evidence or
/// authorize the inbox effect. Repairing the row lets unfinished receipts finish
/// without replaying the already-applied unread mutation.
async fn projection_conflict_receipts(fixture: IngressFixture) {
    use waddle_server::ingress_uow::IngressUowError;
    use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
    use waddle_xmpp::ingress::InboxProjectionMutation;
    use waddle_xmpp::mam::MamTxStoreError;
    let stamp = Utc::now();
    let mut submission = plan(
        &fixture,
        "projection-conflict",
        "projection-conflict-id",
        stamp,
    );
    let owner = fixture.principal.bare_jid().clone();
    let entry = InboxEntry::new(
        "juliet@example.com".parse().expect("peer"),
        ConversationKind::Direct,
        "projection-conflict-id",
        stamp.timestamp(),
    );
    submission
        .plan
        .intents
        .push(IngressEffectIntent::InboxProject {
            owner: owner.clone(),
            mutation: InboxProjectionMutation::Direct {
                entry: entry.clone(),
                increment_unread: true,
            },
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::Durable(DurableEffect::Direct(
            DurableDirectEffect::ProjectInbox {
                owner,
                entry: Box::new(entry),
                increment_unread: true,
            },
        ))));
    let accepted = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("first commit");
    let before = query_wire(&fixture, fixture.principal.bare_jid()).await;
    assert_eq!(fixture.count("inbox_entries WHERE unread = 1").await, 1);
    fixture
        .execute(
            "DELETE FROM ingress_effect_receipts",
            waddle_server::db_params![],
        )
        .await;
    fixture
        .execute(
            "UPDATE mam_messages SET body = ? WHERE id = ?",
            waddle_server::db_params![
                "corrupt archive body".to_owned(),
                "projection-conflict-id".to_owned()
            ],
        )
        .await;
    let failure = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect_err("projection contradiction");
    assert_eq!(failure.class(), IngressDecisionClass::IntentContradiction);
    assert!(!failure.class().advances());
    assert!(matches!(
        failure.source,
        IngressUowError::MamStore(MamTxStoreError::ProjectionConflict { .. })
    ));
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert_eq!(fixture.count("inbox_entries WHERE unread = 1").await, 1);
    assert_eq!(
        query_wire(&fixture, fixture.principal.bare_jid()).await[0]
            .body
            .as_deref(),
        Some("corrupt archive body")
    );
    fixture
        .execute(
            "UPDATE mam_messages SET body = ? WHERE id = ?",
            waddle_server::db_params![
                "archive body".to_owned(),
                "projection-conflict-id".to_owned()
            ],
        )
        .await;
    let repaired = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("receipts repaired");
    assert_eq!(repaired.archive_ids, accepted.archive_ids);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 2);
    assert_eq!(fixture.count("inbox_entries WHERE unread = 1").await, 1);
    let after = query_wire(&fixture, fixture.principal.bare_jid()).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(after[0].ordinal, before[0].ordinal);
    assert_eq!(after[0].timestamp, before[0].timestamp);
    fixture.close().await;
}
backend_tests!(
    projection_conflict_receipts_sqlite,
    projection_conflict_receipts_postgres,
    projection_conflict_receipts
);

async fn direct_retry_projection(fixture: IngressFixture, retraction: bool) {
    let make = |archive_id: &str, resource: &str, wire_id: &str| {
        let mut submission = plan(&fixture, "direct-reconnect", archive_id, Utc::now());
        submission.sender = fixture
            .principal
            .bare_jid()
            .with_resource_str(resource)
            .expect("resource");
        submission.plan.sanitized_message.from = Some(submission.sender.clone().into());
        submission.plan.sanitized_message.id = Some(xmpp_parsers::message::Id(wire_id.into()));
        if retraction {
            submission.plan.sanitized_message.bodies.clear();
            submission.plan.sanitized_message.payloads.push(
                waddle_xmpp::xep::xep0424::build_retract_element("original-target"),
            );
        }
        submission.digest_input = waddle_xmpp::ingress::DigestInput::from_parsed(
            &submission.plan.sanitized_message,
            &waddle_xmpp::ingress::DigestContext {
                target: submission.target.clone(),
                server_authorities: vec![fixture.principal.bare_jid().clone()],
                stanza_lang: None,
            },
        )
        .expect("digest");
        let source = submission.plan.sanitized_message.clone();
        let Effect::Durable(DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
            archive,
            message,
            ..
        })) = &mut submission.plan.plan[0].effect
        else {
            panic!("archive");
        };
        let mut stamped = source;
        waddle_xmpp_core::xep0359::add_stanza_id(
            &mut stamped,
            &StanzaId::new(archive_id, archive.clone().into()),
        );
        let archived_at = message.timestamp;
        **message = waddle_xmpp::mam::projection::build_direct_archived_message(
            &archive.clone().into(),
            fixture.principal.bare_jid().clone().into(),
            stamped.to.as_ref().expect("target").to_bare().into(),
            &stamped,
        );
        message.timestamp = archived_at;
        submission
    };
    let first = commit_submission(
        &fixture.uow,
        &make("original-archive", "first", "first-wire"),
        1,
    )
    .await
    .expect("first commit");
    let retry = commit_submission(
        &fixture.uow,
        &make("provisional-archive", "reconnected", "second-wire"),
        1,
    )
    .await
    .expect("retry uses canonical wire identity");
    assert_eq!(retry.archive_ids, first.archive_ids);
    let rows = query_wire(&fixture, fixture.principal.bare_jid()).await;
    assert_eq!(rows.len(), 1);
    let xml: minidom::Element = rows[0]
        .stanza_xml
        .as_deref()
        .expect("full projection")
        .parse()
        .expect("XML");
    assert_eq!(xml.attr("id"), Some("first-wire"));
    assert_eq!(xml.attr("from"), Some("romeo@example.com/first"));
    fixture.close().await;
}
async fn direct_restore(fixture: IngressFixture) {
    direct_retry_projection(fixture, false).await;
}
async fn direct_retract_restore(fixture: IngressFixture) {
    direct_retry_projection(fixture, true).await;
}
backend_tests!(
    direct_retraction_retry_sqlite,
    direct_retraction_retry_postgres,
    direct_retract_restore
);
backend_tests!(
    direct_retry_preserves_wire_identity_sqlite,
    direct_retry_preserves_wire_identity_postgres,
    direct_restore
);
