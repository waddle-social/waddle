//! The live call notification effect runs as one writer closure: one write
//! transaction at its own call site, the same conflict outcomes as before,
//! a wake of the notification outbox only after the commit, and nothing held
//! across an await.
#![cfg(feature = "test-support")]

use std::sync::Arc;
use std::time::Duration;

use jid::BareJid;
use tokio::sync::Notify;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_server::notification_outbox::NotificationOutboxStore;
use waddle_server::test_support::{
    direct_notification_candidate_from_envelope_for_test, notification_outbox_wake_for_test,
};
use waddle_xmpp::ingress::{
    DigestContext, DigestInput, IngressEffectIntent, NotificationActivityMutation,
    NotificationCandidateOutcome,
};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp::xep::xep0353::{build_propose, CallOffer};
use waddle_xmpp_core::xep0359::{add_stanza_id, StanzaId};
use xmpp_parsers::jingle::SessionId;

use crate::ingress_support::IngressFixture;
use crate::writer_support::writer_transactions;

const NOTIFICATION_SITE: &str = "ingress/execute_notification.rs";

fn recipient() -> BareJid {
    "juliet@example.com".parse().expect("recipient")
}

/// A committed plan whose one external effect records a call candidate for
/// the recipient: the frozen obligation and the effect.
async fn call_decision(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let mut submission = fixture.submission(Some(id), "");
    let recipient = recipient();
    let message = &mut submission.plan.sanitized_message;
    message.bodies.clear();
    message.payloads.push(build_propose(
        SessionId(format!("{id}-session")),
        CallOffer::audio_only(),
    ));
    let stamp = StanzaId::new(id, recipient.clone().into());
    let candidate = direct_notification_candidate_from_envelope_for_test(
        message,
        &recipient,
        message.from.as_ref().expect("sender"),
        &stamp,
    )
    .expect("call candidate");
    submission.digest_input = DigestInput::from_parsed(
        message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![fixture.principal.bare_jid().clone(), recipient.clone()],
            stanza_lang: None,
        },
    )
    .expect("call digest");
    add_stanza_id(message, &stamp);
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

/// The fixture with its notification schema, and the outbox wake its
/// transactions raise.
async fn notifying_fixture() -> (IngressFixture, Arc<Notify>) {
    let fixture = IngressFixture::sqlite().await;
    NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("notification schema");
    let wake = notification_outbox_wake_for_test(&fixture.uow);
    (fixture, wake)
}

/// Whether the outbox was woken, consuming the wake.
async fn woken(wake: &Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(50), wake.notified())
        .await
        .is_ok()
}

/// Make recording the effect's receipt fail after its candidate was written,
/// so the transaction rolls back with a candidate and its custody pending.
async fn fail_receipts(fixture: &IngressFixture) {
    fixture
        .execute(
            "CREATE TRIGGER refuse_receipts BEFORE INSERT ON ingress_effect_receipts BEGIN SELECT RAISE(ABORT, 'refused'); END",
            (),
        )
        .await;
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
