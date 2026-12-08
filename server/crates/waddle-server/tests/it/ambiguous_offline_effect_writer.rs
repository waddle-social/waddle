//! The ambiguous-offline handoff runs as one writer closure: one write
//! transaction at its own call site, the same refusals and rollbacks as
//! before, and nothing held across an await.
#![cfg(feature = "test-support")]

use std::time::Duration;

use jid::FullJid;
use waddle_server::db::DatabaseMamStorage;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_server::ingress_uow::{SendAttemptRepository, SendClaim, SendObligation};
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::mam::{ArchivedMessage, MamStorage};
use waddle_xmpp::ownership::NodeIdentity;
use waddle_xmpp::pending_delivery::QuotaPolicy;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp::xep::xep0334::{add_hint, Hint};
use waddle_xmpp_core::xep0359::StanzaId;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    measured_as, notifying_fixture, pending_storage, recipient, woken, writer_totals,
    WriterTransactions,
};

const AMBIGUOUS_SITE: &str = "ingress/execute_ambiguous_offline.rs";

/// How the stored message is archived before the handoff.
#[derive(Clone, Copy)]
enum Archive {
    /// The recipient's archive holds the copy the route recorded.
    Stored,
    /// The route records a copy the archive does not hold.
    Missing,
    /// The message may not be archived, so its copy is held transiently.
    Hinted,
}

fn resource() -> FullJid {
    "juliet@example.com/phone".parse().expect("resource")
}

/// A committed direct route to the recipient's one resource, whose send
/// started and then expired: the state in which the handoff replaces the
/// send with offline custody.
async fn expired_send(fixture: &IngressFixture, id: &str, archive: Archive) -> IngressDecision {
    let resource = resource();
    let bare = recipient();
    let route = EffectMessageIdentity::capture_ordinal(1);
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: bare.clone(),
        fanout: vec![resource.clone()],
        route_identity: route.clone(),
    };
    let mut submission = fixture.submission(Some(id), "recovered after a lost acknowledgement");
    submission.plan.intents = vec![intent.clone()];
    if let Archive::Hinted = archive {
        add_hint(
            &mut submission.plan.sanitized_message,
            Hint::NoPermanentStore,
        );
    } else {
        let stamp = StanzaId::new(format!("{id}-archive"), bare.clone().into());
        submission
            .plan
            .intents
            .push(IngressEffectIntent::ArchiveAuthoritative {
                ordinal: None,
                archive: bare.clone(),
                by: bare.clone(),
                stanza_id: stamp.clone(),
                archived_at: chrono::Utc::now(),
            });
        if let Archive::Stored = archive {
            let mut message =
                ArchivedMessage::for_test(submission.sender.clone().into(), bare.clone().into());
            message.id = stamp.id.clone();
            message.stanza_id = Some(stamp);
            DatabaseMamStorage::new(fixture.db.clone())
                .store_message(&bare, &message)
                .await
                .expect("the archived copy");
        }
    }
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::Delivery(ExternalDeliveryEffect::QueueDetached {
            route_identity: Some(route),
            call_setup: None,
            bare,
            resources: vec![resource.clone()],
            stanza: Box::new(waddle_xmpp::Stanza::Message(
                submission.plan.sanitized_message.clone(),
            )),
        }),
    ))];
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the direct route");
    let obligation = SendObligation {
        message: decision.message_key.expect("canonical message"),
        receipt: decision.route_progress[0].receipt.clone(),
        recipient: resource,
    };
    let mut tx = fixture.uow.begin().await.expect("claim");
    let SendClaim::Acquired(lease) = SendAttemptRepository::claim(
        &mut tx,
        &obligation,
        &NodeIdentity::local(),
        Duration::from_secs(5),
    )
    .await
    .expect("claim") else {
        panic!("a fresh lease")
    };
    assert!(SendAttemptRepository::start(&mut tx, &lease)
        .await
        .expect("start"));
    tx.commit().await.expect("commit the start");
    fixture
        .execute("UPDATE ingress_send_attempts SET expires_at_ms = 0", ())
        .await;
    decision
}

/// Rows the handoff leaves: pending copies, receipts and pinned archive
/// custody.
struct Left {
    pending: i64,
    receipts: i64,
    pinned: i64,
}

/// Execute the handoff for `archive`, assert what it leaves and measure its
/// writer transactions.
async fn handoff_scenario(
    archive: Archive,
    expected: ExternalOutcome,
    left: Left,
) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let (fixture, wake) = notifying_fixture().await;
    let storage = pending_storage(&fixture, QuotaPolicy::Unlimited).await;
    let decision = expired_send(&fixture, "ambiguous", archive).await;

    assert_eq!(
        fixture
            .first_effect_outcome_with(&decision, Some(&storage))
            .await,
        expected
    );

    assert_eq!(fixture.count("pending_delivery").await, left.pending);
    assert_eq!(
        fixture.count("ingress_effect_receipts").await,
        left.receipts
    );
    assert_eq!(
        fixture
            .count("ingress_archive_dispatch WHERE pending_row_id <> ''")
            .await,
        left.pinned
    );
    assert!(!woken(&wake).await, "a handoff records no candidate");
    let measured = writer_totals(&guard, AMBIGUOUS_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archived_copy_is_handed_off_in_one_committed_write_transaction() {
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 33.0,
        },
        || {
            handoff_scenario(
                Archive::Stored,
                ExternalOutcome::Done,
                Left {
                    pending: 1,
                    receipts: 1,
                    pinned: 1,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_copy_is_handed_off_in_one_committed_write_transaction() {
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 26.0,
        },
        || {
            handoff_scenario(
                Archive::Hinted,
                ExternalOutcome::Done,
                Left {
                    pending: 1,
                    receipts: 1,
                    pinned: 0,
                },
            )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_whose_archive_is_missing_rolls_its_custody_back() {
    measured_as(
        &WriterTransactions {
            commits: 0,
            rollbacks: 1,
            statements: 25.0,
        },
        || {
            handoff_scenario(
                Archive::Missing,
                ExternalOutcome::Failed,
                Left {
                    pending: 0,
                    receipts: 0,
                    pinned: 0,
                },
            )
        },
    )
    .await;
}
