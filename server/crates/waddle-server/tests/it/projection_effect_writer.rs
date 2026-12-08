//! The local projection effect runs as one writer closure: one write
//! transaction at its own call site, the same conflict outcomes as before,
//! and nothing held across an await.
#![cfg(feature = "test-support")]

// Only its in-process deployment and room fixtures are used here.
#[allow(dead_code, unused_imports)]
#[path = "s2s_inbound_muc_support/mod.rs"]
mod s2s_inbound_muc_support;

use std::time::Duration;

use jid::BareJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::direct::ExternalDirectEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, ExternalEffect, ExternalOutcome, ImmediateSink, IngressDecision, IngressSubmission,
    PlannedEffect,
};
use waddle_xmpp::ingress::{DeliveryKey, IngressEffectIntent, NotificationActivityMutation};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

use crate::ingress_support::IngressFixture;
use s2s_inbound_muc_support::{
    local_groupchat, local_join, local_receives, local_set, Hosted, ARRIVES, ROOM,
};

const PROJECTION_SITE: &str = "ingress/execute_projection.rs";

fn conversation() -> BareJid {
    "juliet@example.com".parse().expect("conversation")
}

/// A submission whose one external effect applies an outbound-message
/// activity projection for the sender.
fn activity_plan(fixture: &IngressFixture, origin: &str) -> IngressSubmission {
    let owner = fixture.principal.bare_jid().clone();
    let mut submission = fixture.submission(Some(origin), "activity");
    let mutation = NotificationActivityMutation::OutboundMessage {
        conversation: conversation(),
        committed_at_ms: 200,
    };
    submission.plan.intents = vec![IngressEffectIntent::NotificationActivityPreview {
        owner: owner.clone(),
        mutation: mutation.clone(),
    }];
    submission.plan.plan = vec![PlannedEffect::new(Effect::External(
        ExternalEffect::Direct(ExternalDirectEffect::NotificationActivity { owner, mutation }),
    ))];
    submission
}

async fn commit(fixture: &IngressFixture, origin: &str) -> IngressDecision {
    commit_submission(&fixture.uow, &activity_plan(fixture, origin), 5)
        .await
        .expect("commit the activity plan")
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

/// The writer transactions the projection effect ran, with outcome counts.
struct ProjectionTransactions {
    commits: u64,
    rollbacks: u64,
    statements: f64,
}

fn projection_transactions(guard: &test_support::MetricsTestGuard) -> ProjectionTransactions {
    let sites = guard.writer_sites(PROJECTION_SITE);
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
    ProjectionTransactions {
        commits: count("commit"),
        rollbacks: count("rollback"),
        statements: guard.writer_statements(site).expect("statements"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_projection_effect_is_one_committed_write_transaction() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let decision = commit(&fixture, "projection-origin").await;
    assert_eq!(fixture.count("notification_activity").await, 0);

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Done);

    assert_eq!(fixture.count("notification_activity").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert_eq!(fixture.count("ingress_deliveries").await, 1);
    let transaction = projection_transactions(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (1, 0));
    // The entry's statements, the canonical lock, intent load and acceptance
    // time, the binding's epoch lock, intent check and delivery record, the
    // receipt probe, the projection write, and the settlement with its
    // receipt: every statement runs inside the one closure.
    assert_eq!(transaction.statements, 19.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_projection_does_not_apply_twice() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let decision = commit(&fixture, "projection-replay").await;

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Done);
    fixture
        .execute(
            "UPDATE notification_activity SET updated_at_ms = 1, last_active_at_ms = 1",
            (),
        )
        .await;
    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Done);

    assert_eq!(
        fixture
            .count("notification_activity WHERE last_active_at_ms = 1 AND updated_at_ms = 1")
            .await,
        1,
        "the receipted projection is not applied again"
    );
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    let transaction = projection_transactions(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (2, 0));
    assert_eq!(transaction.statements, 38.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_key_bound_to_another_message_rolls_everything_back() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let decision = commit(&fixture, "projection-conflict").await;
    let other = commit_submission(&fixture.uow, &fixture.submission(Some("other"), "other"), 5)
        .await
        .expect("commit another message");
    let key = decision.message_key.expect("message key");
    let intent = IngressEffectIntent::NotificationActivityPreview {
        owner: fixture.principal.bare_jid().clone(),
        mutation: NotificationActivityMutation::OutboundMessage {
            conversation: conversation(),
            committed_at_ms: 200,
        },
    };
    let delivery = DeliveryKey::effect(key, &intent.semantic_key());
    fixture
        .execute(
            "INSERT INTO ingress_deliveries (delivery_key, message_key) VALUES (?, ?)",
            waddle_server::db_params![
                delivery.to_storage().to_string(),
                other
                    .message_key
                    .expect("other key")
                    .to_storage()
                    .to_string()
            ],
        )
        .await;

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Failed);

    assert_eq!(fixture.count("notification_activity").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert_eq!(fixture.count("ingress_deliveries").await, 1);
    let transaction = projection_transactions(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    // Up to the conflicting delivery record, exactly the statements the
    // awaited transaction ran before it was dropped.
    assert_eq!(transaction.statements, 14.0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_effect_the_commit_did_not_record_conflicts_and_changes_nothing() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let mut decision = commit(&fixture, "projection-foreign").await;
    let ExternalEffect::Direct(ExternalDirectEffect::NotificationActivity { owner, .. }) =
        &mut decision.external[0]
    else {
        panic!("activity effect");
    };
    *owner = "other@example.com".parse().expect("foreign owner");

    assert_eq!(execute(&fixture, &decision).await, ExternalOutcome::Failed);

    assert_eq!(fixture.count("notification_activity").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    assert_eq!(fixture.count("ingress_deliveries").await, 0);
    let transaction = projection_transactions(&guard);
    assert_eq!((transaction.commits, transaction.rollbacks), (0, 1));
    assert_eq!(transaction.statements, 7.0);
    fixture.close().await;
}

/// The inbox refresh of a room message is sealed to the original audience and
/// checks the projection's delivery binding in one committed write transaction
/// of its own call site, beside the activity projection's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sealed_inbox_refresh_is_one_committed_write_transaction() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let hosted = Hosted::start(Default::default(), |_| {}).await;
    let mut alice = hosted.room_creator("alice", "desk").await;
    local_join(&mut alice, ROOM, "alice").await;
    let mut bob = hosted.client("bob", "desk").await;
    let grant = minidom::Element::builder("query", "http://jabber.org/protocol/muc#admin")
        .append(
            minidom::Element::builder("item", "http://jabber.org/protocol/muc#admin")
                .attr(
                    minidom::rxml::xml_ncname!("affiliation").to_owned(),
                    "member",
                )
                .attr(
                    minidom::rxml::xml_ncname!("jid").to_owned(),
                    "bob@example.com",
                )
                .build(),
        )
        .build();
    local_set(&mut alice, ROOM, "grant-1", grant).await;
    local_join(&mut bob, ROOM, "bob").await;

    local_groupchat(&mut alice, ROOM, "sealed-1", "hello").await;
    local_receives(&mut alice, ARRIVES, |stanza| {
        stanza.name() == "message" && stanza.attr("id") == Some("sealed-1")
    })
    .await
    .expect("the sender's reflection");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let sites = guard.writer_sites(PROJECTION_SITE);
    assert_eq!(
        sites.len(),
        2,
        "the sealed refresh and the activity projection run at their own call sites: {sites:?}"
    );
    let mut transactions: Vec<(f64, u64, u64)> = sites
        .iter()
        .map(|site| {
            let count = |outcome: &str| {
                guard
                    .histogram_count(
                        "waddle.db.writer.hold",
                        &[("site", site.as_str()), ("outcome", outcome)],
                    )
                    .unwrap_or(0)
            };
            (
                guard.writer_statements(site).expect("statements"),
                count("commit"),
                count("rollback"),
            )
        })
        .collect();
    transactions.sort_by(|left, right| left.0.total_cmp(&right.0));
    // The sealed refresh: the entry's epoch lock, then the binding lookup.
    // The projection: the whole settlement of the one local activity write.
    assert_eq!(transactions, [(2.0, 1, 0), (17.0, 1, 0)]);
}
