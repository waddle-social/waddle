//! Each live-delivery step is one typed command: one write transaction on the
//! tenant's writer thread, with the statements the step ran as interactive
//! transactions and the same outcomes, errors and retry classes.
use std::future::Future;
use std::time::Duration;

use jid::FullJid;
use waddle_xmpp::ingress::EffectMessageIdentity;
use waddle_xmpp::ownership::NodeIdentity;
use waddle_xmpp::telemetry::db_writer::install_db_writer_observer;
use waddle_xmpp::telemetry::test_support::{self, MetricsTestGuard};
use waddle_xmpp::Stanza;

use super::{
    claim_command, settle_command, start_command, status_command, Admission, Claimed, Started,
};
use crate::ingress::commit::commit_submission;
use crate::ingress::test_support::IngressFixture;
use crate::ingress_uow::{
    DbRetryClass, IngressUowError, SendAttemptRepository, SendClaim, SendLease,
};
use crate::server::routes::interpret::{FullJidDeliveryOutcome, SmIngressAppendContext};
use waddle_xmpp::ingress::IngressEffectIntent;

/// Statements every command runs before its own: the epoch lock and the two
/// lineage reads of a durable database.
const ENTRY: f64 = 3.0;

#[track_caller]
fn here() -> &'static str {
    waddle_db::TxSite::caller().label()
}

async fn recorded(fixture: &IngressFixture) -> (SmIngressAppendContext, FullJid, Stanza) {
    let target: FullJid = "juliet@example.com/phone".parse().expect("target");
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: target.to_bare(),
        fanout: vec![target.clone()],
        route_identity: EffectMessageIdentity::capture_ordinal(1),
    };
    let mut submission = fixture.submission(None, "one live delivery");
    submission.plan.intents = vec![intent.clone()];
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit");
    (
        SmIngressAppendContext {
            message_key: decision.message_key.expect("key"),
            receipt: crate::ingress::receipt_key(&intent).expect("receipt"),
            received_at: None,
            archive_positions: vec![],
            dispatch_stream: None,
            authority: crate::ingress::append_authority::AppendAuthority::Verified,
        },
        target,
        Stanza::Message(submission.plan.sanitized_message),
    )
}

fn open() -> Admission {
    Admission {
        admitted: true,
        cancellation: None,
        stop: None,
    }
}

/// The steps of one delivery. Each is a `#[track_caller]` wrapper so a test
/// can pair its own location with the site the step reports.
struct Steps<'a> {
    fixture: &'a IngressFixture,
    context: SmIngressAppendContext,
    target: FullJid,
    stanza: Stanza,
    owner: NodeIdentity,
}

impl<'a> Steps<'a> {
    async fn new(fixture: &'a IngressFixture) -> Self {
        let (context, target, stanza) = recorded(fixture).await;
        Self {
            fixture,
            context,
            target,
            stanza,
            owner: NodeIdentity::local(),
        }
    }

    #[track_caller]
    fn claim(
        &self,
        admission: &Admission,
    ) -> impl Future<Output = Result<Claimed, IngressUowError>> + '_ {
        claim_command(
            &self.fixture.uow,
            &self.context,
            &self.target,
            &self.stanza,
            false,
            &self.owner,
            admission,
        )
    }

    #[track_caller]
    fn status(
        &self,
    ) -> impl Future<Output = Result<Option<FullJidDeliveryOutcome>, IngressUowError>> + '_ {
        status_command(&self.fixture.uow, &self.context, &self.target)
    }

    #[track_caller]
    fn start(
        &self,
        lease: &SendLease,
    ) -> impl Future<Output = Result<Started, IngressUowError>> + '_ {
        start_command(
            &self.fixture.uow,
            &self.context,
            &self.target,
            &super::obligation(&self.context, &self.target),
            lease,
            &open(),
        )
    }

    #[track_caller]
    fn settle(
        &self,
        lease: &SendLease,
        delivered: bool,
    ) -> impl Future<Output = Result<(), IngressUowError>> + '_ {
        settle_command(&self.fixture.uow, lease, delivered)
    }

    async fn lease(&self) -> SendLease {
        match self.claim(&open()).await.expect("claim") {
            Claimed::Claim(SendClaim::Acquired(lease)) => lease,
            _ => panic!("the first claim acquires the lease"),
        }
    }

    async fn attempt_state(&self) -> Option<i64> {
        let conn = self.fixture.db.guard().await.expect("guard");
        let mut rows = conn
            .query("SELECT state FROM ingress_send_attempts", ())
            .await
            .expect("attempt state");
        rows.next()
            .await
            .expect("next")
            .map(|row| row.get(0).expect("state"))
    }
}

async fn hold_count(guard: &MetricsTestGuard, site: &str, outcome: &str) -> u64 {
    for _ in 0..200 {
        let found = guard.histogram_count(
            "waddle.db.writer.hold",
            &[("site", site), ("outcome", outcome)],
        );
        if let Some(count) = found.filter(|count| *count > 0) {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    0
}

fn statements(guard: &MetricsTestGuard, site: &str) -> Option<f64> {
    guard.histogram_sum("waddle.db.tx.statements", &[("site", site)])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_start_and_settle_are_each_one_write_transaction_at_their_site() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    let admission = open();

    let (claim_site, claimed) = (here(), steps.claim(&admission).await);
    let Ok(Claimed::Claim(SendClaim::Acquired(lease))) = claimed else {
        panic!("the claim acquires the lease");
    };
    let (start_site, started) = (here(), steps.start(&lease).await);
    assert!(matches!(started, Ok(Started::Ready)));
    let (settle_site, settled) = (here(), steps.settle(&lease, true).await);
    settled.expect("settle");

    for site in [claim_site, start_site, settle_site] {
        assert!(
            site.starts_with("server/src/ingress/live_delivery_command_tests.rs:"),
            "{site}"
        );
        assert_eq!(hold_count(&guard, site, "commit").await, 1);
    }
    // Claim: authorize (intents 2, envelope 1, archive positions 1), envelope 1,
    // direct-stanza envelope 1, status (custody 2, receipt 1, progress 2,
    // carbon receipt 1, attempt 2), claim (attempt 2, upsert 1).
    assert_eq!(statements(&guard, claim_site), Some(ENTRY + 17.0));
    // Start: authorize 4, accepted status 6, lock and start 2.
    assert_eq!(statements(&guard, start_site), Some(ENTRY + 12.0));
    // Settle: lock and complete.
    assert_eq!(statements(&guard, settle_site), Some(ENTRY + 2.0));
    assert_eq!(steps.attempt_state().await, Some(2));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_is_one_write_transaction_and_reports_what_the_steps_recorded() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    assert_eq!(steps.status().await.expect("status"), None);
    let lease = steps.lease().await;
    let (site, status) = (here(), steps.status().await);
    assert_eq!(
        status.expect("status"),
        Some(FullJidDeliveryOutcome::MaybeCommitted)
    );
    steps.start(&lease).await.expect("start");
    steps.settle(&lease, true).await.expect("settle");
    assert_eq!(
        steps.status().await.expect("status"),
        Some(FullJidDeliveryOutcome::Delivered)
    );
    assert_eq!(hold_count(&guard, site, "commit").await, 1);
    // Authorize 4, accepted status 6, attempt status 2.
    assert_eq!(statements(&guard, site), Some(ENTRY + 12.0));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_claim_reports_busy_ambiguous_then_completed() {
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    let lease = steps.lease().await;
    assert!(matches!(
        steps.claim(&open()).await,
        Ok(Claimed::Claim(SendClaim::Busy))
    ));
    assert!(matches!(steps.start(&lease).await, Ok(Started::Ready)));
    assert!(matches!(
        steps.claim(&open()).await,
        Ok(Claimed::Claim(SendClaim::Ambiguous))
    ));
    steps.settle(&lease, true).await.expect("settle");
    assert!(matches!(
        steps.claim(&open()).await,
        Ok(Claimed::Status(FullJidDeliveryOutcome::Delivered))
    ));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unauthorized_claim_or_a_stopped_authority_rolls_the_claim_back() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let mut steps = Steps::new(&fixture).await;

    let stopped = Admission {
        admitted: false,
        cancellation: None,
        stop: None,
    };
    let (site, result) = (here(), steps.claim(&stopped).await);
    assert!(matches!(result, Err(IngressUowError::AuthorityStopped)));
    assert_eq!(hold_count(&guard, site, "rollback").await, 1);
    assert_eq!(fixture.count("ingress_send_attempts").await, 0);

    steps.context.receipt.semantic_identity_hash = [42; 32];
    let (site, result) = (here(), steps.claim(&open()).await);
    assert!(matches!(result, Err(IngressUowError::EffectIntentConflict)));
    assert_eq!(hold_count(&guard, site, "rollback").await, 1);
    assert_eq!(fixture.count("ingress_send_attempts").await, 0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_lease_refuses_the_start_and_the_settlement_without_writing() {
    let guard = test_support::acquire().await;
    install_db_writer_observer();
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    let lease = steps.lease().await;
    fixture
        .execute("UPDATE ingress_send_attempts SET lease_token = 'taken'", ())
        .await;

    // A refused start is a normal outcome that wrote nothing: the transaction
    // rolls back, as it did when the caller dropped it.
    let (site, started) = (here(), steps.start(&lease).await);
    assert!(matches!(started, Ok(Started::Refused)));
    assert_eq!(hold_count(&guard, site, "rollback").await, 1);

    for delivered in [true, false] {
        let result = steps.settle(&lease, delivered).await;
        assert!(
            matches!(result, Err(IngressUowError::InvalidStoredSendAttempt)),
            "{result:?}"
        );
    }
    assert_eq!(steps.attempt_state().await, Some(0));
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_completion_keeps_the_started_attempt_and_its_retry_class() {
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    let lease = steps.lease().await;
    steps.start(&lease).await.expect("start");
    fixture.execute("CREATE TRIGGER fail_send_completion BEFORE UPDATE ON ingress_send_attempts WHEN NEW.state = 2 BEGIN SELECT RAISE(ABORT, 'lost completion'); END", ()).await;

    let command = steps
        .settle(&lease, true)
        .await
        .expect_err("completion is refused");
    assert_eq!(steps.attempt_state().await, Some(1), "still Started");

    let mut interactive = fixture.uow.begin().await.expect("begin");
    let uow_error = SendAttemptRepository::complete(&mut interactive, &lease)
        .await
        .expect_err("the interactive completion fails the same way");
    assert_eq!(command.retry_class(), uow_error.retry_class());
    assert_eq!(command.retry_class(), DbRetryClass::NotRetryable);
    assert!(matches!(command, IngressUowError::Database { .. }));
    drop(interactive);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_that_cannot_reach_the_writer_in_time_never_runs() {
    let fixture = IngressFixture::sqlite().await;
    let steps = Steps::new(&fixture).await;
    let held = fixture.db.begin_immediate().await.expect("hold the writer");
    let started = std::time::Instant::now();
    let result = steps.claim(&open()).await;
    assert!(
        matches!(result, Err(IngressUowError::Timeout)),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_millis(800));
    held.rollback().await.expect("release");
    // Give a wrongly retained command time to run before looking.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.count("ingress_send_attempts").await, 0);
    fixture.close().await;
}
