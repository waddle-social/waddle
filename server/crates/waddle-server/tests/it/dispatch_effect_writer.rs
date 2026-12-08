//! The effect-path dispatch probes run as writer closures: the archive
//! position and readiness reads of the dispatch ordering, the transient
//! delivery's receipt time and the pending-replay turn check are each one
//! write transaction at their own call site, with the same answers and
//! failures as before, and nothing is held across an await.
#![cfg(feature = "test-support")]

use jid::FullJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_server::pending_delivery::{PendingDispatchGate, PendingDispatchReadiness};
use waddle_xmpp::ingress::{FrozenStanzaError, IngressEffectIntent, NormalizedTarget};
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp::xep::xep0334::{add_hint, Hint};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::xep0359::StanzaId;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    measured_as, pending_storage, recipient, relay_carbons, writer_totals, WriterTransactions,
};

const ARCHIVE_DISPATCH_SITE: &str = "ingress/archive_dispatch.rs";
const STORAGE_HINT_SITE: &str = "ingress/storage_hint.rs";
const PENDING_DISPATCH_SITE: &str = "ingress/pending_dispatch.rs";

fn expected(commits: u64, rollbacks: u64, statements: u32) -> WriterTransactions {
    WriterTransactions {
        commits,
        rollbacks,
        statements: f64::from(statements),
    }
}

/// Break the archive dispatch ledger the readiness probes read.
async fn hide_dispatch_ledger(fixture: &IngressFixture) {
    fixture
        .execute(
            "ALTER TABLE ingress_archive_dispatch RENAME TO ingress_archive_dispatch_hidden",
            (),
        )
        .await;
}

/// A committed rejection whose one effect is the error reply frame.
async fn error_reply(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let mut submission = fixture.submission(Some(id), "denied body");
    let error = StanzaError::new(
        ErrorType::Auth,
        DefinedCondition::NotAuthorized,
        "en",
        "denied",
    );
    let mut reply = submission.plan.sanitized_message.clone();
    reply.type_ = xmpp_parsers::message::MessageType::Error;
    reply.to = reply.from.take();
    reply.payloads.push(error.clone().into());
    submission.plan.error_reply = Some(Stanza::Message(reply));
    submission.plan.rejection = Some(
        waddle_server::ingress::effects::PlanRejection::AuthorizationDenied(
            waddle_server::ingress::effects::AuthorizationDeniedReason::Forbidden,
        ),
    );
    submission
        .plan
        .intents
        .push(IngressEffectIntent::ErrorReply {
            recipient: "romeo@example.com/phone".parse().expect("recipient"),
            error: FrozenStanzaError::from_xmpp(&error).expect("frozen error"),
        });
    commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("commit the rejection")
}

/// What an effect execution answers.
#[derive(Clone, Copy)]
enum Dispatch {
    /// An error reply frame, whose archive positions are read.
    Frame,
    /// A remote carbon obligation, whose readiness is read.
    Relay,
}

async fn dispatch_scenario(
    dispatch: Dispatch,
    hidden: bool,
    expected: ExternalOutcome,
) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let decision = match dispatch {
        Dispatch::Frame => error_reply(&fixture, "dispatch-frame").await,
        Dispatch::Relay => relay_carbons(&fixture, "dispatch-relay").await.0,
    };
    if hidden {
        hide_dispatch_ledger(&fixture).await;
    }
    assert_eq!(fixture.first_effect_outcome(&decision).await, expected);
    let measured = writer_totals(&guard, ARCHIVE_DISPATCH_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_reply_reads_its_archive_positions_in_one_transaction() {
    measured_as(&expected(1, 0, 4), || {
        dispatch_scenario(
            Dispatch::Frame,
            false,
            ExternalOutcome::AwaitingFrameDelivery,
        )
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_carbon_reads_its_dispatch_readiness_in_one_transaction() {
    measured_as(&expected(1, 0, 5), || {
        dispatch_scenario(Dispatch::Relay, false, ExternalOutcome::Failed)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_dispatch_ledger_rolls_the_probe_back_and_leaves_the_effect_pending() {
    measured_as(&expected(0, 1, 5), || {
        dispatch_scenario(Dispatch::Relay, true, ExternalOutcome::Uncertain)
    })
    .await;
}

fn resource() -> FullJid {
    "juliet@example.com/phone".parse().expect("resource")
}

/// A committed no-store message to the recipient's one resource, whose
/// single delivery attempt is made from its recorded receipt time.
async fn transient_message(fixture: &IngressFixture, id: &str) -> IngressDecision {
    let target = resource();
    let mut submission = fixture.submission(Some(id), "transient");
    submission.target = NormalizedTarget::Full(target.clone());
    submission.plan.sanitized_message.to = Some(target.clone().into());
    add_hint(&mut submission.plan.sanitized_message, Hint::NoStore);
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::Delivery(ExternalDeliveryEffect::QueueDetached {
            route_identity: None,
            call_setup: None,
            bare: recipient(),
            resources: vec![target],
            stanza: Box::new(Stanza::Message(submission.plan.sanitized_message.clone())),
        }),
    ))];
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the transient message")
}

async fn transient_scenario(vanished: bool) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let decision = transient_message(&fixture, "transient").await;
    assert!(decision.external_receipts[0].is_empty());
    if vanished {
        fixture
            .execute("UPDATE ingress_messages SET created_at = 'not a time'", ())
            .await;
    }
    fixture.first_effect_outcome(&decision).await;
    let measured = writer_totals(&guard, STORAGE_HINT_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_delivery_reads_its_receipt_time_in_one_transaction() {
    measured_as(&expected(1, 0, 4), || transient_scenario(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_delivery_of_a_vanished_message_rolls_back_without_a_time() {
    measured_as(&expected(0, 1, 4), || transient_scenario(true)).await;
}

async fn pending_turn_scenario(
    hidden: bool,
    expected: Option<PendingDispatchReadiness>,
) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let _storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let authority = fixture.authority().await;
    if hidden {
        hide_dispatch_ledger(&fixture).await;
    }
    let _ = fixture.submission(Some("pending-turn"), "held");
    let row = PendingRow {
        id: PendingRowId::fresh(),
        recipient: recipient(),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Archived(StanzaId::new("held", recipient().into())),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let turn = authority.check_turn(&row, &resource(), None).await;
    match (&turn, expected) {
        (Ok(turn), Some(expected)) => assert_eq!(*turn, expected),
        (Err(_), None) => {}
        (other, expected) => panic!("expected {expected:?}, got {other:?}"),
    }
    let measured = writer_totals(&guard, PENDING_DISPATCH_SITE);
    drop(authority);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_replay_turn_is_one_committed_transaction() {
    measured_as(&expected(1, 0, 6), || {
        pending_turn_scenario(false, Some(PendingDispatchReadiness::Ready))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_ledger_leaves_the_pending_replay_turn_unavailable() {
    measured_as(&expected(0, 1, 4), || pending_turn_scenario(true, None)).await;
}
