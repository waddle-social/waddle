//! Terminalization runs as one writer closure: one write transaction at its
//! own call site that proves the receipts and terminalizes the message, with
//! the same outcomes as before, and nothing held across an await.
#![cfg(feature = "test-support")]

use waddle_server::ingress::execute::terminalize_if_complete;
use waddle_server::ingress_uow::EffectReceiptRepository;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::telemetry::attributes::IngressEffectExecutionPhase;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support;

use crate::ingress_support::IngressFixture;
use crate::writer_support::{measured_as, relay_carbons, writer_transactions, WriterTransactions};

const TERMINALIZE_SITE: &str = "ingress/execute/implementation.rs";

/// How the committed message stands when terminalization is tried.
#[derive(Clone, Copy)]
enum Standing {
    /// Its one obligation has no receipt.
    Owed,
    /// Its one obligation has its receipt.
    Receipted,
    /// Receipted, and tried twice: the second finds it terminal already.
    TriedTwice,
    /// No such message was committed.
    Unknown,
    /// Receipted, but no terminal proof can be written.
    Unwritable,
}

/// What the attempts answer and leave.
struct Expect {
    /// Whether the last attempt found the message complete; `None` when it
    /// failed.
    complete: Option<bool>,
    terminal: i64,
}

async fn terminalize_scenario(standing: Standing, expect: &Expect) -> WriterTransactions {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let (decision, receipt) = relay_carbons(&fixture, "terminalize").await;
    let committed = decision.message_key.expect("canonical key");
    let phase = IngressEffectExecutionPhase::Live;
    if matches!(
        standing,
        Standing::Receipted | Standing::TriedTwice | Standing::Unwritable
    ) {
        EffectReceiptRepository::record_receipt_pooled(
            &fixture.db,
            committed,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )
        .await
        .expect("record the receipt");
    }
    if matches!(standing, Standing::Unwritable) {
        fixture
            .execute(
                "CREATE TRIGGER refuse_terminal BEFORE UPDATE ON ingress_messages BEGIN SELECT RAISE(ABORT, 'refused'); END",
                (),
            )
            .await;
    }
    let key = match standing {
        Standing::Unknown => MessageKey::new(),
        _ => committed,
    };
    if matches!(standing, Standing::TriedTwice) {
        assert!(terminalize_if_complete(&fixture.uow, key, phase)
            .await
            .expect("terminalize"));
    }
    let answer = terminalize_if_complete(&fixture.uow, key, phase).await;
    match (&answer, expect.complete) {
        (Ok(complete), Some(expected)) => assert_eq!(*complete, expected),
        (Err(_), None) => {}
        (other, expected) => panic!("expected {expected:?}, got {other:?}"),
    }
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        expect.terminal
    );
    let measured = writer_transactions(&guard, TERMINALIZE_SITE);
    fixture.close().await;
    measured
}

async fn measured(standing: Standing, expect: Expect, expected: WriterTransactions) {
    measured_as(&expected, || terminalize_scenario(standing, &expect)).await;
}

fn expected(commits: u64, rollbacks: u64, statements: u32) -> WriterTransactions {
    WriterTransactions {
        commits,
        rollbacks,
        statements: f64::from(statements),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owed_message_commits_without_terminalizing() {
    measured(
        Standing::Owed,
        Expect {
            complete: Some(false),
            terminal: 0,
        },
        expected(1, 0, 5),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receipted_message_terminalizes_in_one_transaction() {
    measured(
        Standing::Receipted,
        Expect {
            complete: Some(true),
            terminal: 1,
        },
        expected(1, 0, 10),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_message_stays_terminal_and_complete() {
    measured(
        Standing::TriedTwice,
        Expect {
            complete: Some(true),
            terminal: 1,
        },
        expected(2, 0, 19),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_message_is_not_complete() {
    measured(
        Standing::Unknown,
        Expect {
            complete: Some(false),
            terminal: 0,
        },
        expected(1, 0, 4),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_terminal_proof_rolls_the_attempt_back() {
    measured(
        Standing::Unwritable,
        Expect {
            complete: None,
            terminal: 0,
        },
        expected(0, 1, 8),
    )
    .await;
}
