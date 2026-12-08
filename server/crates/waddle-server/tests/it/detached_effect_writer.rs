//! A detached delivery's progress runs as one writer closure: once a resource
//! has accepted its copy, recording it and settling the route's receipt is one
//! write transaction at its own call site, with the same outcomes and the
//! same rollback as before, and nothing is held across an await.
#![cfg(feature = "test-support")]

use jid::FullJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::{ExternalDeliveryEffect, PeerDeliveryKind};
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{ExternalEffect, ExternalOutcome, IngressDecision, PlannedEffect};
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;
use waddle_xmpp::Stanza;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{
    fail_receipts, measured_as, recipient, writer_totals, WriterTransactions,
};

const DETACHED_SITE: &str = "ingress/execute_detached.rs";

fn resource(name: &str) -> FullJid {
    format!("juliet@example.com/{name}")
        .parse()
        .expect("resource")
}

/// A committed direct route to the recipient's resources, one effect each.
async fn direct_route(
    fixture: &IngressFixture,
    id: &str,
    resources: &[FullJid],
) -> IngressDecision {
    let mut submission = fixture.submission(Some(id), "routed");
    submission.plan.intents = vec![IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: recipient(),
        fanout: resources.to_vec(),
        route_identity: EffectMessageIdentity::capture_ordinal(1),
    }];
    submission.plan.plan = resources
        .iter()
        .map(|target| {
            PlannedEffect::new(Effect::External(ExternalEffect::Delivery(
                ExternalDeliveryEffect::RouteToPeer {
                    route_identity: Some(EffectMessageIdentity::capture_ordinal(1)),
                    jid: target.clone(),
                    stanza: Box::new(Stanza::Message(submission.plan.sanitized_message.clone())),
                    kind: PeerDeliveryKind::RegistryFrame,
                    call_setup: None,
                },
            )))
        })
        .collect();
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the route")
}

/// What an execution of the route leaves.
struct Left {
    /// Delivery progress rows, one per resource that accepted its copy.
    progress: i64,
    /// Receipts: the route's, once every resource accepted.
    receipts: i64,
}

async fn detached_scenario(
    accepting: &[&str],
    fail: bool,
    expected: ExternalOutcome,
    left: Left,
) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let registry = ConnectionRegistry::new();
    let mut inboxes = Vec::new();
    let resources: Vec<FullJid> = accepting.iter().map(|name| resource(name)).collect();
    for target in &resources {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        registry.register_with_carbons(target.clone(), tx, false);
        inboxes.push(rx);
    }
    let decision = direct_route(&fixture, "detached", &resources).await;
    if fail {
        fail_receipts(&fixture).await;
    }
    let deps = waddle_server::ingress::Deps::new(&registry, "example.com");
    let report = waddle_server::ingress::execute::execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &waddle_server::ingress::ImmediateSink,
        &deps,
        std::time::Duration::from_secs(5),
    )
    .await;
    assert_eq!(report.outcomes[0].1, expected);
    assert_eq!(
        fixture.count("ingress_delivery_receipts").await,
        left.progress
    );
    assert_eq!(
        fixture.count("ingress_effect_receipts").await,
        left.receipts
    );
    let measured = writer_totals(&guard, DETACHED_SITE);
    fixture.close().await;
    measured
}

fn expected(commits: u64, rollbacks: u64, statements: u32) -> WriterTransactions {
    WriterTransactions {
        commits,
        rollbacks,
        statements: f64::from(statements),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_copy_records_its_progress_and_settles_the_route_in_one_transaction() {
    measured_as(&expected(1, 0, 11), || {
        detached_scenario(
            &["phone"],
            false,
            ExternalOutcome::Done,
            Left {
                progress: 1,
                receipts: 1,
            },
        )
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_accepted_copy_of_a_fanout_records_its_own_progress_transaction() {
    measured_as(&expected(2, 0, 18), || {
        detached_scenario(
            &["phone", "tablet"],
            false,
            ExternalOutcome::Done,
            Left {
                progress: 2,
                receipts: 1,
            },
        )
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_route_receipt_rolls_the_progress_back_with_it() {
    measured_as(&expected(0, 1, 11), || {
        detached_scenario(
            &["phone"],
            true,
            ExternalOutcome::Uncertain,
            Left {
                progress: 0,
                receipts: 0,
            },
        )
    })
    .await;
}
