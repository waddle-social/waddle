//! The writer transactions one effect ran, read from the writer metrics, and
//! the notification outbox fixture the effect suites share.
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use waddle_server::notification_outbox::NotificationOutboxStore;
use waddle_server::test_support::notification_outbox_wake_for_test;
use waddle_xmpp::telemetry::test_support::MetricsTestGuard;

use jid::BareJid;
use waddle_server::db_params;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::{Effect, EffectSink, PlanSink};
use waddle_server::ingress::{
    EffectReceiptKey, ExternalEffect, IngressDecision, IngressSubmission, PlannedEffect,
};
use waddle_server::notification_outbox::NotificationCandidate;
use waddle_server::pending_delivery::DatabasePendingDeliveryStorage;
use waddle_server::test_support::direct_notification_candidate_from_envelope_for_test;
use waddle_xmpp::ingress::{
    DigestContext, DigestInput, IngressEffectIntent, PendingDeliveryMutation,
};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, QuotaPolicy};
use waddle_xmpp::protocol::CarbonKind;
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
#[derive(Debug, PartialEq)]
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

/// The recipient's offline store on the fixture's own database, where an
/// effect's transaction reaches it.
pub async fn pending_storage(
    fixture: &IngressFixture,
    quota: QuotaPolicy,
) -> Arc<dyn PendingDeliveryStorage> {
    Arc::new(
        DatabasePendingDeliveryStorage::from_database(fixture.db.clone(), quota)
            .await
            .expect("pending schema"),
    )
}

/// The recorded obligation that `row` is held for its recipient.
pub fn pending_intent(row: &PendingRow) -> IngressEffectIntent {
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

/// Record the recipient's account as retired, as its retirement does.
pub async fn retire_recipient(fixture: &IngressFixture) {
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

/// The transactions labelled with any call site that contains `fragment`,
/// summed, for an effect whose transactions are opened at several call sites.
pub fn writer_totals(guard: &MetricsTestGuard, fragment: &str) -> WriterTransactions {
    let mut total = WriterTransactions {
        commits: 0,
        rollbacks: 0,
        statements: 0.0,
    };
    for site in guard.writer_sites(fragment) {
        let count = |outcome: &str| {
            guard
                .histogram_count(
                    "waddle.db.writer.hold",
                    &[("site", site.as_str()), ("outcome", outcome)],
                )
                .unwrap_or(0)
        };
        total.commits += count("commit");
        total.rollbacks += count("rollback");
        total.statements += guard.writer_statements(&site).unwrap_or(0.0);
    }
    total
}

/// How many times a scenario may run before its writer transactions are
/// taken to differ from what they should be.
const MEASUREMENT_ATTEMPTS: usize = 5;

/// Run `scenario`, which returns the writer transactions it measured, until
/// they equal `expected`.
///
/// The writer metrics are process-wide: another test of this binary that
/// reaches the same call site while the scenario runs adds its transactions
/// to the measurement. Such a run differs from `expected` only until the
/// other test is done, whereas a change to the effect's transactions differs
/// on every run.
pub async fn measured_as<F, Fut>(expected: &WriterTransactions, mut scenario: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = WriterTransactions>,
{
    let mut last = None;
    for _ in 0..MEASUREMENT_ATTEMPTS {
        let measured = scenario().await;
        if &measured == expected {
            return;
        }
        last = Some(measured);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("the effect's writer transactions are {last:?} on every run, not {expected:?}");
}

/// A committed remote carbon obligation for the sender's own account.
pub async fn relay_carbons(
    fixture: &IngressFixture,
    origin: &str,
) -> (IngressDecision, EffectReceiptKey) {
    let mut submission = fixture.submission(Some(origin), "relayed carbon");
    let owner = submission.sender.to_bare();
    let exclude = vec![submission.sender.clone()];
    submission.plan.intents = vec![IngressEffectIntent::RelayCarbons {
        owner: owner.clone(),
        exclude: exclude.clone(),
        kind: CarbonKind::Sent,
    }];
    let sink = PlanSink::new();
    sink.observe_sender(&submission.sender);
    sink.record(PlannedEffect::new(Effect::External(
        ExternalEffect::Delivery(ExternalDeliveryEffect::RelayCarbons {
            owner,
            exclude,
            message: Box::new(submission.plan.sanitized_message.clone()),
            kind: CarbonKind::Sent,
            origin: None,
        }),
    )));
    submission.plan.plan = sink.take().0;
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit the remote carbon");
    let receipt = decision.external_receipts[0][0].clone();
    (decision, receipt)
}

/// Every row of `sql`, each rendered as one string with `quote()`d columns, so
/// two databases can be compared row for row.
pub async fn text_rows(fixture: &IngressFixture, sql: &str) -> Vec<String> {
    let conn = fixture.db.guard().await.expect("database guard");
    let mut rows = conn.query(sql, ()).await.expect("text rows query");
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.expect("text row") {
        out.push(row.get::<String>(0).expect("text column"));
    }
    out
}
