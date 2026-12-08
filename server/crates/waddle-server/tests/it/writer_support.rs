//! The writer transactions one effect ran, read from the writer metrics, and
//! the notification outbox fixture the effect suites share.
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use waddle_server::notification_outbox::NotificationOutboxStore;
use waddle_server::test_support::notification_outbox_wake_for_test;
use waddle_xmpp::telemetry::test_support::MetricsTestGuard;

use jid::BareJid;
use waddle_server::ingress::IngressSubmission;
use waddle_server::notification_outbox::NotificationCandidate;
use waddle_server::test_support::direct_notification_candidate_from_envelope_for_test;
use waddle_xmpp::ingress::{DigestContext, DigestInput};
use waddle_xmpp::xep::xep0353::{build_propose, CallOffer};
use waddle_xmpp_core::xep0359::{add_stanza_id, StanzaId};
use xmpp_parsers::jingle::SessionId;

use crate::ingress_support::IngressFixture;

/// The account every effect suite delivers to.
pub fn recipient() -> BareJid {
    "juliet@example.com".parse().expect("recipient")
}

/// A call proposal to the recipient, its archive stamp and the notification
/// candidate it records.
pub struct CallObligation {
    pub submission: IngressSubmission,
    pub stamp: StanzaId,
    pub candidate: NotificationCandidate,
}

pub fn call_obligation(fixture: &IngressFixture, id: &str) -> CallObligation {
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
            server_authorities: vec![fixture.principal.bare_jid().clone(), recipient],
            stanza_lang: None,
        },
    )
    .expect("call digest");
    add_stanza_id(message, &stamp);
    CallObligation {
        submission,
        stamp,
        candidate,
    }
}

/// The write transactions an effect ran at one call site, with outcome counts.
pub struct WriterTransactions {
    pub commits: u64,
    pub rollbacks: u64,
    pub statements: f64,
}

/// The transactions labelled with the call site that contains `fragment`.
/// The effect's transactions must all carry one call site.
pub fn writer_transactions(guard: &MetricsTestGuard, fragment: &str) -> WriterTransactions {
    let sites = guard.writer_sites(fragment);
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
    WriterTransactions {
        commits: count("commit"),
        rollbacks: count("rollback"),
        statements: guard.writer_statements(site).expect("statements"),
    }
}

/// The fixture with its notification schema, and the outbox wake its
/// transactions raise.
pub async fn notifying_fixture() -> (IngressFixture, Arc<Notify>) {
    let fixture = IngressFixture::sqlite().await;
    NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("notification schema");
    let wake = notification_outbox_wake_for_test(&fixture.uow);
    (fixture, wake)
}

/// Whether the outbox was woken, consuming the wake.
pub async fn woken(wake: &Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(50), wake.notified())
        .await
        .is_ok()
}

/// Make recording an effect's receipt fail, so a transaction that wrote its
/// custody first rolls back with it pending.
pub async fn fail_receipts(fixture: &IngressFixture) {
    fixture
        .execute(
            "CREATE TRIGGER refuse_receipts BEFORE INSERT ON ingress_effect_receipts BEGIN SELECT RAISE(ABORT, 'refused'); END",
            (),
        )
        .await;
}
