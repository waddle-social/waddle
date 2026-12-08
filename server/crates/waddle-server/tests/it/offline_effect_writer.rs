//! The offline delivery effect runs as one writer closure: one write
//! transaction at its own call site, the same refusals and rollbacks as
//! before, a wake of the notification outbox only after the commit, and
//! nothing held across an await.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use jid::BareJid;
use waddle_server::db_params;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::{
    ExternalDeliveryEffect, PreparedOfflineNotification,
};
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{
    ExternalEffect, ExternalOutcome, IngressDecision, IngressSubmission, PlannedEffect,
};
use waddle_server::pending_delivery::DatabasePendingDeliveryStorage;
use waddle_xmpp::ingress::{
    IngressEffectIntent, NotificationActivityMutation, NotificationCandidateOutcome,
    PendingDeliveryMutation,
};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp_core::xep0359::StanzaId;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    call_obligation, fail_receipts, notifying_fixture, recipient, woken, writer_transactions,
    CallObligation,
};

const OFFLINE_SITE: &str = "ingress/execute_offline.rs";

/// The recipient's offline store on the fixture's own database, where the
/// effect's transaction reaches it.
async fn pending_storage(
    fixture: &IngressFixture,
    quota: QuotaPolicy,
) -> Arc<dyn PendingDeliveryStorage> {
    Arc::new(
        DatabasePendingDeliveryStorage::from_database(fixture.db.clone(), quota)
            .await
            .expect("pending schema"),
    )
}

fn pending_intent(row: &PendingRow) -> IngressEffectIntent {
    let mutation = match &row.payload {
        PendingPayload::Archived(stamp) => PendingDeliveryMutation::Archived {
            recipient: row.recipient.clone(),
            row_id: row.id.clone(),
            archive_stanza_id: stamp.clone(),
        },
        PendingPayload::Transient(_) => PendingDeliveryMutation::Transient {
            recipient: row.recipient.clone(),
            row_id: row.id.clone(),
        },
    };
    IngressEffectIntent::PendingDelivery { mutation }
}

fn notification_intent(
    row: &PendingRow,
    mutation: impl FnOnce(BareJid, StanzaId) -> NotificationActivityMutation,
) -> IngressEffectIntent {
    let PendingPayload::Archived(stamp) = &row.payload else {
        panic!("an archived row carries the notification")
    };
    IngressEffectIntent::NotificationActivityPreview {
        owner: row.recipient.clone(),
        mutation: mutation(row.recipient.clone(), stamp.clone()),
    }
}

/// Commit a plan whose one external effect queues `row` for the recipient
/// with `intents` as its frozen obligations.
async fn commit_offline(
    fixture: &IngressFixture,
    mut submission: IngressSubmission,
    row: PendingRow,
    prepared_notification: PreparedOfflineNotification,
    intents: Vec<IngressEffectIntent>,
) -> IngressDecision {
    submission.plan.intents = intents;
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::Delivery(ExternalDeliveryEffect::QueueOfflineDelivery {
            row,
            prepared_notification,
            original_message: Box::new(submission.plan.sanitized_message.clone()),
        }),
    ))];
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the offline obligation")
}

/// A transient row: custody and its receipt, with no notification.
async fn transient_decision(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let submission = fixture.submission(Some(id), "offline body");
    let row = PendingRow {
        id: PendingRowId::fresh(),
        recipient: recipient(),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Transient(Box::new(submission.plan.sanitized_message.clone())),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let intents = vec![pending_intent(&row)];
    commit_offline(
        fixture,
        submission,
        row,
        PreparedOfflineNotification::Suppressed,
        intents,
    )
    .await
}

/// An archived row recording a call candidate and its offline marker with
/// its custody: the pending row, the candidate and the marker.
async fn archived_decision(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let CallObligation {
        submission,
        stamp,
        candidate,
    } = call_obligation(fixture, id);
    let row = PendingRow {
        id: PendingRowId::fresh(),
        recipient: recipient(),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Archived(stamp),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let intents = vec![
        pending_intent(&row),
        notification_intent(&row, |conversation, archive_stanza_id| {
            NotificationActivityMutation::NotificationCandidate {
                conversation,
                archive_stanza_id,
                outcome: NotificationCandidateOutcome::Inserted,
            }
        }),
        notification_intent(&row, |conversation, archive_stanza_id| {
            NotificationActivityMutation::OfflineDelivery {
                conversation,
                archive_stanza_id,
            }
        }),
    ];
    commit_offline(
        fixture,
        submission,
        row,
        PreparedOfflineNotification::Prepared(Box::new(candidate)),
        intents,
    )
    .await
}

/// Record the recipient's account as retired, as its retirement does.
async fn retire_recipient(fixture: &IngressFixture) {
    fixture
        .execute(
            "INSERT INTO retired_account_jids (jid_key, localpart_key, retired_at_ms) VALUES (?, ?, ?)",
            db_params![
                recipient().to_string(),
                "juliet".to_string(),
                chrono::Utc::now().timestamp_millis()
            ],
        )
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_row_is_stored_in_one_committed_write_transaction() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let decision = transient_decision(&fixture, "offline-transient").await;

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        ExternalOutcome::Done
    );

    assert_eq!(fixture.count("pending_delivery").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert!(!woken(&wake).await, "a transient row has no candidate");
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    assert_eq!(transaction.statements, 14.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archived_row_commits_its_candidate_and_wakes_only_after_the_commit() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let decision = archived_decision(&fixture, "offline-archived").await;
    assert!(!woken(&wake).await, "committing the plan does not wake");

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        ExternalOutcome::Done
    );

    assert_eq!(
        fixture
            .count("pending_delivery WHERE notification_outboxed_at_ms IS NOT NULL")
            .await,
        1
    );
    assert_eq!(fixture.count("notification_candidates").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 3);
    assert!(woken(&wake).await, "the committed candidate wakes");
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    assert_eq!(transaction.statements, 39.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_effect_commits_without_a_second_row_or_wake() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let decision = archived_decision(&fixture, "offline-replay").await;

    for _ in 0..2 {
        assert_eq!(
            fixture
                .first_effect_outcome_with(&decision, Some(&storage))
                .await,
            ExternalOutcome::Done
        );
    }

    assert_eq!(fixture.count("pending_delivery").await, 1);
    assert_eq!(fixture.count("notification_candidates").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 3);
    assert!(woken(&wake).await, "the first execution wakes");
    assert!(!woken(&wake).await, "the replay records no candidate");
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (2, 0));
    assert_eq!(transaction.statements, 47.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retired_recipient_keeps_nothing_and_still_settles() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    retire_recipient(&fixture).await;
    let decision = archived_decision(&fixture, "offline-retired").await;

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        ExternalOutcome::Done
    );

    assert_eq!(fixture.count("pending_delivery").await, 0);
    assert_eq!(fixture.count("notification_candidates").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 3);
    assert!(!woken(&wake).await, "a refused row records no candidate");
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    assert_eq!(transaction.statements, 18.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_store_refuses_the_row_and_settles_the_refusal() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::CountCap { max_rows: 0 }).await;
    let decision = archived_decision(&fixture, "offline-full").await;

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        ExternalOutcome::Done
    );

    assert_eq!(fixture.count("pending_delivery").await, 0);
    assert_eq!(fixture.count("notification_candidates").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 3);
    assert!(!woken(&wake).await);
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    assert_eq!(transaction.statements, 19.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rolled_back_row_leaves_no_rows_and_does_not_wake() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let decision = archived_decision(&fixture, "offline-rollback").await;
    fail_receipts(&fixture).await;

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        ExternalOutcome::Uncertain
    );

    assert_eq!(fixture.count("pending_delivery").await, 0);
    assert_eq!(fixture.count("notification_candidates").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert!(
        !woken(&wake).await,
        "a candidate written in a transaction that rolled back never wakes the outbox"
    );
    let transaction = writer_transactions(&guard, OFFLINE_SITE);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    assert_eq!(transaction.statements, 32.0);
    fixture.close().await;
}
