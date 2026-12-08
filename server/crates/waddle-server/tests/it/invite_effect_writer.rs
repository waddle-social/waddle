//! The invitation effect runs as two writer closures, one before its live
//! delivery and one after: each is one committed write transaction at its own
//! call site, with the same refusals and rollbacks as before, and nothing is
//! held across an await.
#![cfg(feature = "test-support")]

use jid::FullJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::invite::MucUserRoute;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    fail_receipts, measured_as, notifying_fixture, pending_intent, pending_storage, recipient,
    retire_recipient, woken, writer_totals, WriterTransactions,
};

const INVITE_SITE: &str = "ingress/execute_invite.rs";

fn resource() -> FullJid {
    "juliet@example.com/phone".parse().expect("resource")
}

/// A committed invitation to the recipient's one resource, with its
/// transient fallback, recorded as the route and the fallback it owes.
async fn invitation(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let route_identity = EffectMessageIdentity::capture_ordinal(1);
    let mut submission = fixture.submission(Some(id), "invitation");
    let fallback = PendingRow {
        id: PendingRowId::fresh(),
        recipient: recipient(),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Transient(Box::new(submission.plan.sanitized_message.clone())),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let route = MucUserRoute {
        route_identity: Some(route_identity.clone()),
        recipient: recipient(),
        resources: vec![resource()],
        message: Box::new(submission.plan.sanitized_message.clone()),
        fallback: fallback.clone(),
        failure: None,
    };
    submission.plan.intents = vec![
        IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: recipient(),
            fanout: vec![resource()],
            route_identity,
        },
        pending_intent(&fallback),
    ];
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::RouteToPeer(route),
    ))];
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the invitation")
}

/// How the invitation's recipient and its store stand when it is delivered.
#[derive(Clone, Copy)]
enum Store {
    Open,
    Full,
    Retired,
}

/// Rows the invitation leaves: the stored fallback and the receipts of its
/// route and fallback.
struct Left {
    pending: i64,
    receipts: i64,
}

/// Deliver the invitation once (twice for a replay), assert what it leaves
/// and measure its writer transactions.
async fn invitation_scenario(
    store: Store,
    replays: usize,
    fail: bool,
    expected: ExternalOutcome,
    left: Left,
) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let quota = match store {
        Store::Full => QuotaPolicy::CountCap { max_rows: 0 },
        Store::Open | Store::Retired => QuotaPolicy::Unlimited,
    };
    let storage = pending_storage(&fixture, quota).await;
    if let Store::Retired = store {
        retire_recipient(&fixture).await;
    }
    let decision = invitation(&fixture, "invite").await;
    if fail {
        fail_receipts(&fixture).await;
    }

    for _ in 0..=replays {
        assert_eq!(
            fixture
                .first_effect_outcome_with(&decision, Some(&storage))
                .await,
            expected
        );
    }

    assert_eq!(fixture.count("pending_delivery").await, left.pending);
    assert_eq!(
        fixture.count("ingress_effect_receipts").await,
        left.receipts
    );
    assert_eq!(fixture.count("ingress_send_attempts").await, 0);
    assert!(!woken(&wake).await, "an invitation records no candidate");
    let measured = writer_totals(&guard, INVITE_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undelivered_invitation_stores_its_fallback_in_committed_transactions() {
    measured_as(
        &WriterTransactions {
            commits: 2,
            rollbacks: 0,
            statements: 39.0,
        },
        || {
            invitation_scenario(
                Store::Open,
                0,
                false,
                ExternalOutcome::Done,
                Left {
                    pending: 1,
                    receipts: 2,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_invitation_commits_without_a_second_fallback() {
    measured_as(
        &WriterTransactions {
            commits: 3,
            rollbacks: 0,
            statements: 53.0,
        },
        || {
            invitation_scenario(
                Store::Open,
                1,
                false,
                ExternalOutcome::Done,
                Left {
                    pending: 1,
                    receipts: 2,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_store_keeps_the_invitation_retryable() {
    measured_as(
        &WriterTransactions {
            commits: 2,
            rollbacks: 0,
            statements: 31.0,
        },
        || {
            invitation_scenario(
                Store::Full,
                0,
                false,
                ExternalOutcome::Uncertain,
                Left {
                    pending: 0,
                    receipts: 0,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retired_recipient_keeps_nothing_and_still_settles() {
    measured_as(
        &WriterTransactions {
            commits: 2,
            rollbacks: 0,
            statements: 38.0,
        },
        || {
            invitation_scenario(
                Store::Retired,
                0,
                false,
                ExternalOutcome::Done,
                Left {
                    pending: 0,
                    receipts: 2,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rolled_back_settlement_leaves_no_fallback_and_no_receipts() {
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 1,
            statements: 37.0,
        },
        || {
            invitation_scenario(
                Store::Open,
                0,
                true,
                ExternalOutcome::Uncertain,
                Left {
                    pending: 0,
                    receipts: 0,
                },
            )
        },
    )
    .await;
}
