//! The live call notification effect runs as one writer closure: one write
//! transaction at its own call site, the same conflict outcomes as before,
//! a wake of the notification outbox only after the commit, and nothing held
//! across an await.
#![cfg(feature = "test-support")]

use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_xmpp::ingress::{
    IngressEffectIntent, NotificationActivityMutation, NotificationCandidateOutcome,
};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    call_obligation, fail_receipts, notifying_fixture, recipient, woken, writer_transactions,
    CallObligation,
};

const NOTIFICATION_SITE: &str = "ingress/execute_notification.rs";

/// A committed plan whose one external effect records a call candidate for
/// the recipient: the frozen obligation and the effect.
async fn call_decision(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let CallObligation {
        mut submission,
        stamp,
        candidate,
    } = call_obligation(fixture, id);
    let recipient = recipient();
    submission.plan.intents = vec![IngressEffectIntent::NotificationActivityPreview {
        owner: recipient.clone(),
        mutation: NotificationActivityMutation::NotificationCandidate {
            conversation: recipient,
            archive_stanza_id: stamp,
            outcome: NotificationCandidateOutcome::Inserted,
        },
    }];
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::Delivery(ExternalDeliveryEffect::NotificationCandidate {
            candidate: Box::new(candidate),
        }),
    ))];
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the call obligation")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_notification_effect_is_one_committed_write_transaction() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let decision = call_decision(&fixture, "call-effect").await;
    assert!(!woken(&wake).await, "committing the plan does not wake");

    assert_eq!(
        fixture.first_effect_outcome(&decision).await,
        ExternalOutcome::Done
    );

    assert_eq!(
        fixture
            .count("notification_candidates WHERE class = 'call'")
            .await,
        1
    );
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert_eq!(fixture.count("ingress_effect_descendants").await, 1);
    assert!(woken(&wake).await, "the committed call candidate wakes");
    let transaction = writer_transactions(&guard, NOTIFICATION_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    // The entry's statements, the canonical lock, receipt probe and acceptance
    // time, the candidate insert with its lineage chain, the settlement with
    // its receipt, and the receipt check: every statement runs inside the one
    // closure, the same count the awaited transaction ran.
    assert_eq!(transaction.statements, 29.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_effect_commits_without_a_second_candidate_or_wake() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let decision = call_decision(&fixture, "call-replay").await;

    assert_eq!(
        fixture.first_effect_outcome(&decision).await,
        ExternalOutcome::Done
    );
    assert!(woken(&wake).await, "the first execution wakes");
    assert_eq!(
        fixture.first_effect_outcome(&decision).await,
        ExternalOutcome::Done
    );

    assert_eq!(
        fixture
            .count("notification_candidates WHERE class = 'call'")
            .await,
        1
    );
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert!(!woken(&wake).await, "the replay records no candidate");
    let transaction = writer_transactions(&guard, NOTIFICATION_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (2, 0));
    // The first execution's statements, then the replay's: the entry, the
    // canonical lock and the receipt probe that finds it settled.
    assert_eq!(transaction.statements, 34.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrecorded_receipt_shape_conflicts_and_changes_nothing() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let mut decision = call_decision(&fixture, "call-conflict").await;
    decision.external_receipts[0].clear();

    assert_eq!(
        fixture.first_effect_outcome(&decision).await,
        ExternalOutcome::Uncertain
    );

    assert_eq!(fixture.count("notification_candidates").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert_eq!(fixture.count("ingress_effect_descendants").await, 0);
    assert!(!woken(&wake).await);
    let transaction = writer_transactions(&guard, NOTIFICATION_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    // The entry's statements, the canonical lock and the receipt comparison
    // that refuses: what the awaited transaction ran before it was dropped.
    assert_eq!(transaction.statements, 4.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rolled_back_candidate_leaves_no_rows_and_does_not_wake() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let decision = call_decision(&fixture, "call-rollback").await;
    fail_receipts(&fixture).await;

    assert_eq!(
        fixture.first_effect_outcome(&decision).await,
        ExternalOutcome::Uncertain
    );

    assert_eq!(fixture.count("notification_candidates").await, 0);
    assert_eq!(fixture.count("ingress_effect_descendants").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert!(
        !woken(&wake).await,
        "a candidate written in a transaction that rolled back never wakes the outbox"
    );
    let transaction = writer_transactions(&guard, NOTIFICATION_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    // Everything up to the receipt insert that fails: what the awaited
    // transaction ran before it was dropped.
    assert_eq!(transaction.statements, 28.0);
    fixture.close().await;
}
