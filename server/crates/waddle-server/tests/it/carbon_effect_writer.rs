//! The carbon effects' transactions run as writer closures: each read or
//! write of a carbon obligation's progress is one write transaction at its
//! own call site, with the same outcomes as before, and nothing is held
//! across an await.
#![cfg(feature = "test-support")]

use std::time::Duration;

use jid::FullJid;
use kameo::actor::Spawn;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{Deps, ExternalEffect, ExternalOutcome, ImmediateSink, PlannedEffect};
use waddle_server::ingress_uow::IngressUowError;
use waddle_server::test_support::{
    carbon_attempted_resources_for_test, carbon_authority_intents_for_test,
    carbon_completed_resources_for_test, carbon_progress_for_test,
};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};
use waddle_xmpp::protocol::CarbonKind;
use waddle_xmpp::registry::{ConnectionRegistry, RegisterUserResource, UserRegistryActor};
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{measured_as, relay_carbons, writer_totals, WriterTransactions};

const PROGRESS_SITE: &str = "ingress/execute_carbon_progress.rs";
const RECEIPTS_SITE: &str = "ingress_uow/carbon_receipts.rs";

fn sibling(name: &str) -> FullJid {
    format!("romeo@example.com/{name}")
        .parse()
        .expect("sibling")
}

/// Three carbon-enabled siblings, one effect each, all delivered.
async fn local_carbons_scenario(site: &str) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let registry = ConnectionRegistry::new();
    let users = UserRegistryActor::spawn(UserRegistryActor::new());
    let mut submission = fixture.submission(Some("local-carbons"), "carbon fanout");
    let source = submission.sender.clone();
    let owner = source.to_bare();
    let mut receivers = Vec::new();
    for name in ["a-first", "b-middle", "c-last"] {
        let resource = sibling(name);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        registry.register_with_carbons(resource.clone(), tx, true);
        receivers.push(rx);
        users
            .ask(RegisterUserResource {
                jid: resource.clone(),
                entry: registry.entry(&resource).expect("registered resource"),
            })
            .await
            .expect("register the resource");
        submission.plan.intents.push(IngressEffectIntent::Carbons {
            carbon_recipients: vec![resource.clone()],
            excluded_source: source.clone(),
            kind: CarbonKind::Sent,
        });
        submission
            .plan
            .plan
            .push(PlannedEffect::new(Effect::External(
                ExternalEffect::Delivery(ExternalDeliveryEffect::Carbons {
                    owner: owner.clone(),
                    recipient: resource,
                    exclude: vec![source.clone()],
                    message: Box::new(submission.plan.sanitized_message.clone()),
                    kind: CarbonKind::Sent,
                }),
            )));
    }
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the carbons");
    let mut deps = Deps::new(&registry, "example.com");
    deps.user_registry = Some(&users);
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report
        .outcomes
        .iter()
        .all(|(_, outcome)| *outcome == ExternalOutcome::Done));
    assert_eq!(report.outcomes.len(), 3);
    for receiver in &mut receivers {
        assert!(receiver.try_recv().is_ok(), "every sibling gets its copy");
    }
    let measured = writer_totals(&guard, site);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_local_carbon_reads_its_recorded_obligation_in_one_transaction() {
    measured_as(
        &WriterTransactions {
            commits: 3,
            rollbacks: 0,
            statements: 21.0,
        },
        || local_carbons_scenario(PROGRESS_SITE),
    )
    .await;
}

/// A remote carbon obligation whose earlier fanout already reached `a-first`
/// is executed; no relay is available, so the effect stays pending.
async fn relay_carbons_scenario(site: &str) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let (decision, receipt) = relay_carbons(&fixture, "relay-carbons").await;
    let key = decision.message_key.expect("canonical key");
    assert!(
        carbon_progress_for_test(&fixture.uow, key, &receipt, &[sibling("a-first")], false)
            .await
            .expect("record the reached resource"),
        "an incomplete record is not a settlement"
    );
    assert_eq!(
        carbon_completed_resources_for_test(&fixture.uow, key, &receipt)
            .await
            .expect("completed resources"),
        vec![sibling("a-first")]
    );
    fixture.first_effect_outcome(&decision).await;
    assert_eq!(fixture.count("ingress_carbon_receipts").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    let measured = writer_totals(&guard, site);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_carbon_effect_reads_its_append_authority_in_one_transaction() {
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 7.0,
        },
        || relay_carbons_scenario(PROGRESS_SITE),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_carbon_progress_is_read_and_recorded_in_committed_transactions() {
    measured_as(
        &WriterTransactions {
            commits: 3,
            rollbacks: 0,
            statements: 13.0,
        },
        || relay_carbons_scenario(RECEIPTS_SITE),
    )
    .await;
}

/// How the fanout's progress is recorded.
#[derive(Clone, Copy)]
enum Progress {
    /// The fanout reached two resources and is not complete.
    Partial,
    /// The fanout is complete and nothing is left in flight.
    Complete,
    /// The fanout is complete but a send of another resource is in flight
    /// with no custody.
    CompleteWithSendInFlight,
    /// The fanout is complete, but its aggregate receipt cannot be recorded.
    CompleteWithoutReceipts,
    /// The recorded progress cannot be written.
    Unwritable,
}

/// How a recording fails, by the error it reports.
#[derive(Debug, PartialEq)]
enum Failure {
    /// A statement was refused by the database.
    Statement,
    /// A receipt write was refused, as the substrate reports it.
    Receipt,
}

fn failure(error: &IngressUowError) -> Failure {
    match error {
        IngressUowError::Database { .. } => Failure::Statement,
        IngressUowError::Substrate(_) => Failure::Receipt,
        other => panic!("unexpected failure {other:?}"),
    }
}

/// What the recording answers and leaves.
struct Expect {
    /// Whether the obligation settled, or how the recording failed.
    settled: Result<bool, Failure>,
    resources: i64,
    receipts: i64,
}

async fn progress_scenario(progress: Progress, expect: &Expect) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let (decision, receipt) = relay_carbons(&fixture, "carbon-progress").await;
    let key = decision.message_key.expect("canonical key");
    let reached = [sibling("a-first"), sibling("b-second")];
    match progress {
        Progress::CompleteWithSendInFlight => {
            fixture
                .execute(
                    "INSERT INTO ingress_send_attempts (message_key, kind, semantic_identity_hash, recipient, node_id, node_incarnation, lease_token, expires_at_ms, state, recovered) VALUES (?, ?, ?, ?, 'node', 'incarnation', 'token', ?, 0, 0)",
                    waddle_server::db_params![
                        key.to_storage().to_string(),
                        receipt.kind.to_storage(),
                        receipt.semantic_identity_hash.to_vec(),
                        sibling("c-third").to_string(),
                        chrono::Utc::now().timestamp_millis() + 600_000
                    ],
                )
                .await;
        }
        Progress::CompleteWithoutReceipts => {
            fixture
                .execute(
                    "CREATE TRIGGER refuse_receipts BEFORE INSERT ON ingress_effect_receipts BEGIN SELECT RAISE(ABORT, 'refused'); END",
                    (),
                )
                .await;
        }
        Progress::Unwritable => {
            fixture
                .execute(
                    "CREATE TRIGGER refuse_carbon_receipts BEFORE INSERT ON ingress_carbon_receipts BEGIN SELECT RAISE(ABORT, 'refused'); END",
                    (),
                )
                .await;
        }
        Progress::Partial | Progress::Complete => {}
    }
    let complete = !matches!(progress, Progress::Partial);
    let settled = carbon_progress_for_test(&fixture.uow, key, &receipt, &reached, complete).await;
    assert_eq!(
        settled.as_ref().map(|settled| *settled).map_err(failure),
        expect.settled
    );
    assert_eq!(
        fixture.count("ingress_carbon_receipts").await,
        expect.resources
    );
    assert_eq!(
        fixture.count("ingress_effect_receipts").await,
        expect.receipts
    );
    let measured = writer_totals(&guard, RECEIPTS_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_fanout_records_its_resources_and_stays_owed() {
    let expect = Expect {
        settled: Ok(true),
        resources: 2,
        receipts: 0,
    };
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 6.0,
        },
        || progress_scenario(Progress::Partial, &expect),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_complete_fanout_records_its_receipt_with_its_resources() {
    let expect = Expect {
        settled: Ok(true),
        resources: 2,
        receipts: 1,
    };
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 9.0,
        },
        || progress_scenario(Progress::Complete, &expect),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_complete_fanout_with_a_send_in_flight_commits_its_resources_unsettled() {
    let expect = Expect {
        settled: Ok(false),
        resources: 2,
        receipts: 0,
    };
    measured_as(
        &WriterTransactions {
            commits: 1,
            rollbacks: 0,
            statements: 10.0,
        },
        || progress_scenario(Progress::CompleteWithSendInFlight, &expect),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_aggregate_receipt_rolls_the_resources_back_with_it() {
    let expect = Expect {
        settled: Err(Failure::Receipt),
        resources: 0,
        receipts: 0,
    };
    measured_as(
        &WriterTransactions {
            commits: 0,
            rollbacks: 1,
            statements: 9.0,
        },
        || progress_scenario(Progress::CompleteWithoutReceipts, &expect),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unwritable_fanout_rolls_back_and_reports_the_failure() {
    let expect = Expect {
        settled: Err(Failure::Statement),
        resources: 0,
        receipts: 0,
    };
    measured_as(
        &WriterTransactions {
            commits: 0,
            rollbacks: 1,
            statements: 5.0,
        },
        || progress_scenario(Progress::Unwritable, &expect),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_for_a_vanished_message_is_refused_without_writing() {
    measured_as(
        &WriterTransactions {
            commits: 0,
            rollbacks: 1,
            statements: 4.0,
        },
        || async {
            let guard = test_support::acquire().await;
            install_db_writer_observer();
            let fixture = IngressFixture::sqlite().await;
            let (_, receipt) = relay_carbons(&fixture, "vanished-carbon").await;
            let settled = carbon_progress_for_test(
                &fixture.uow,
                MessageKey::new(),
                &receipt,
                &[sibling("a-first")],
                true,
            )
            .await;
            assert!(matches!(
                settled,
                Err(IngressUowError::EffectIntentMessageMissing)
            ));
            assert_eq!(fixture.count("ingress_carbon_receipts").await, 0);
            let measured = writer_totals(&guard, RECEIPTS_SITE);
            fixture.close().await;
            measured
        },
    )
    .await;
}

/// The reads of a recorded remote carbon obligation that take no ingress
/// transaction of their own: its attempted resources and its authority.
async fn reads_scenario() -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let (decision, receipt) = relay_carbons(&fixture, "carbon-reads").await;
    let key = decision.message_key.expect("canonical key");
    carbon_progress_for_test(&fixture.uow, key, &receipt, &[sibling("a-first")], false)
        .await
        .expect("record the reached resource");
    fixture
        .execute(
            "INSERT INTO ingress_send_attempts (message_key, kind, semantic_identity_hash, recipient, node_id, node_incarnation, lease_token, expires_at_ms, state, recovered) VALUES (?, ?, ?, ?, 'node', 'incarnation', 'token', ?, 2, 0)",
            waddle_server::db_params![
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec(),
                sibling("b-second").to_string(),
                0_i64
            ],
        )
        .await;
    let mut attempted = carbon_attempted_resources_for_test(&fixture.db, key, &receipt)
        .await
        .expect("attempted resources");
    attempted.sort();
    assert_eq!(attempted, vec![sibling("a-first"), sibling("b-second")]);
    let intents = carbon_authority_intents_for_test(&fixture.db, key)
        .await
        .expect("recorded authority");
    assert!(matches!(
        intents.as_slice(),
        [IngressEffectIntent::RelayCarbons { .. }]
    ));
    let missing = carbon_authority_intents_for_test(&fixture.db, MessageKey::new()).await;
    assert!(matches!(
        missing,
        Err(IngressUowError::EffectIntentMessageMissing)
    ));
    let measured = writer_totals(&guard, RECEIPTS_SITE);
    fixture.close().await;
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_carbon_reads_are_committed_transactions_and_a_missing_message_is_refused() {
    measured_as(
        &WriterTransactions {
            commits: 3,
            rollbacks: 1,
            statements: 9.0,
        },
        reads_scenario,
    )
    .await;
}
