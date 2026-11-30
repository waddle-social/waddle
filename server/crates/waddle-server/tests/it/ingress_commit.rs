#[path = "ingress_support.rs"]
mod ingress_support;

use ingress_support::{IngressFixture, IsolatedPostgresDatabase};
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::direct::DurableDirectEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{
    DurableEffect, IngressDecisionClass, IngressSubmission, PlannedEffect,
};
use waddle_server::ingress_substrate::MessageEnvelope;
use waddle_server::ingress_uow::CanonicalMessageRepository;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage};
use waddle_xmpp_core::xep0359::StanzaId;

fn archive_plan(
    fixture: &IngressFixture,
    origin: Option<&str>,
    body: &str,
    id: &str,
) -> IngressSubmission {
    let mut submission = fixture.submission(origin, body);
    let archive = fixture.principal.bare_jid().clone();
    let stanza_id = StanzaId::new(id, archive.clone().into());
    let mut message = ArchivedMessage::for_test(
        submission
            .plan
            .sanitized_message
            .from
            .clone()
            .expect("sender"),
        submission
            .plan
            .sanitized_message
            .to
            .clone()
            .expect("recipient"),
    );
    message.id = id.to_owned();
    message.body = Some(body.to_owned());
    message.message_type = xmpp_parsers::message::MessageType::Chat;
    message.stanza_id = Some(stanza_id.clone());
    message.origin_id = submission.digest_input.origin().cloned();
    submission
        .plan
        .intents
        .push(IngressEffectIntent::ArchiveAuthoritative {
            archive: archive.clone(),
            stanza_id,
            by: archive.clone(),
            archived_at: message.timestamp,
            ordinal: None,
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::Durable(DurableEffect::Direct(
            DurableDirectEffect::ArchiveDirect {
                archive,
                message: Box::new(message),
                archive_expectation: ArchiveExpectation::Fresh,
            },
        ))));
    submission
}

#[tokio::test]
async fn postgres_isolated_database_is_dropped_when_the_test_panics() {
    let Some(cluster_url) = waddle_ws_test_support::require_test_postgres_url() else {
        return;
    };
    let Some(database) = IsolatedPostgresDatabase::create("panic_cleanup").await else {
        return;
    };
    let name = url::Url::parse(database.url())
        .expect("isolated database URL")
        .path()
        .trim_start_matches('/')
        .to_owned();
    let cluster = sqlx::PgPool::connect(&cluster_url)
        .await
        .expect("Postgres cluster");
    let exists = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1)",
        )
        .bind(&name)
        .fetch_one(&cluster)
        .await
        .expect("inspect isolated database")
    };
    assert!(exists().await);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _database = database;
        panic!("exercise isolated database cleanup");
    }));
    assert!(panic.is_err());
    assert!(!exists().await, "isolated database {name} leaked");
    cluster.close().await;
}

#[path = "ingress_cases/canonical.rs"]
mod canonical;
#[path = "ingress_cases/execution.rs"]
mod execution;
#[path = "ingress_cases/fencing.rs"]
mod fencing;
#[cfg(feature = "clustering")]
#[path = "ingress_cases/mailbox_acceptance.rs"]
mod mailbox_acceptance;
#[path = "ingress_cases/moderation.rs"]
mod moderation;
#[path = "ingress_cases/projections.rs"]
mod projections;
#[path = "ingress_cases/reconciliation.rs"]
mod reconciliation;
#[path = "ingress_cases/rejections.rs"]
mod rejections;
#[path = "ingress_cases/stream.rs"]
mod stream;
#[path = "ingress_cases/tombstone.rs"]
mod tombstone;

#[cfg(feature = "clustering")]
#[path = "ingress_cases/owner_pending.rs"]
mod owner_pending;
#[path = "ingress_cases/replay.rs"]
mod replay;

#[path = "ingress_cases/retention.rs"]
mod retention;

#[path = "ingress_cases/recipient_drift.rs"]
mod recipient_drift;

#[path = "ingress_cases/settlement.rs"]
mod settlement;

#[path = "ingress_cases/maintenance.rs"]
mod maintenance;

#[path = "ingress_cases/detached_progress.rs"]
mod detached_progress;
#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;

#[path = "ingress_cases/detached_contention.rs"]
mod detached_contention;

#[path = "ingress_cases/recovery_receipts.rs"]
mod recovery_receipts;

#[path = "ingress_cases/pending_reconstruction.rs"]
mod pending_reconstruction;

#[path = "ingress_cases/extension_grants.rs"]
mod extension_grants;
#[path = "ingress_cases/extension_identity.rs"]
mod extension_identity;
