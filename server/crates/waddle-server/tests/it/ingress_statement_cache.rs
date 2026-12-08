//! The tenant writer's prepared-statement cache stays effective on the real
//! ingress path: after normal startup (baseline schema, store ensure-schema
//! functions, lineage enrolment) a steady stream of messages is served from
//! the cache, and idempotent runtime DDL interleaved with it moves neither the
//! schema epoch nor the cache.

#[path = "ingress_support.rs"]
pub mod ingress_support;

use std::time::Duration;

use chrono::Utc;
use ingress_support::IngressFixture;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::direct::DurableDirectEffect;
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, DurableEffect, ImmediateSink, IngressSubmission, PlannedEffect,
};
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp_core::xep0359::StanzaId;

fn archived_message(fixture: &IngressFixture, n: usize) -> IngressSubmission {
    let id = format!("stmt-cache-archive-{n}");
    let mut submission = fixture.submission(Some(&format!("stmt-cache-origin-{n}")), "cache body");
    let archive = fixture.principal.bare_jid().clone();
    let stanza_id = StanzaId::new(id.as_str(), archive.clone().into());
    let stamp = Utc::now();
    let mut message = ArchivedMessage::for_test(
        submission.sender.clone().into(),
        submission
            .plan
            .sanitized_message
            .to
            .clone()
            .expect("target"),
    );
    message.id = id.clone();
    message.timestamp = stamp;
    message.body = Some("cache body".to_owned());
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
            archived_at: stamp,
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

/// One message through commit and effect execution.
async fn deliver(fixture: &IngressFixture, n: usize) {
    let submission = archived_message(fixture, n);
    let decision = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("commit");
    let registry = ConnectionRegistry::new();
    let deps = Deps::new(&registry, "example.com");
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report.receipt_failures.is_empty());
}

/// The idempotent schema ensure-functions the server runs at startup and from
/// request handlers; each runs `CREATE ... IF NOT EXISTS` against a schema
/// that already has everything. (`NotificationActivityStore::try_new` is left
/// out on purpose: its presence-show migration rebuilds the table on every
/// call in this schema, which is a real schema change and moves the epoch.)
async fn rerun_ensure_schema(fixture: &IngressFixture) {
    waddle_server::inbox::DatabaseInboxStorage::open(Some(fixture.db.database_url()))
        .await
        .expect("inbox ensure-schema");
    fixture
        .db
        .guard()
        .await
        .expect("guard")
        .execute(
            "CREATE TABLE IF NOT EXISTS stmt_cache_probe (k TEXT PRIMARY KEY)",
            (),
        )
        .await
        .expect("ensure probe table");
}

#[tokio::test]
async fn steady_state_ingress_is_served_from_the_writer_statement_cache() {
    let fixture = IngressFixture::sqlite().await;
    let tenant = fixture.db.tenant_db().clone();
    // Warm up: the first sightings admit each statement, the second caches it.
    for n in 0..12 {
        deliver(&fixture, n).await;
    }
    rerun_ensure_schema(&fixture).await;
    let before = tenant.stmt_cache_stats();
    assert!(
        before.schema_epoch_changes > 0,
        "startup created the schema through real DDL"
    );

    for n in 12..132 {
        deliver(&fixture, n).await;
        if n % 10 == 0 {
            rerun_ensure_schema(&fixture).await;
        }
    }
    let after = tenant.stmt_cache_stats();

    assert_eq!(
        after.schema_epoch_changes, before.schema_epoch_changes,
        "idempotent runtime DDL moved the schema epoch in steady state"
    );
    // A cache is flushed lazily, at its next prepare after the epoch moved, so
    // the last change before the snapshot may flush once inside the window.
    assert!(
        after.writer.clears <= before.writer.clears + 1,
        "cache flushed {} times in steady state",
        after.writer.clears - before.writer.clears
    );
    assert_eq!(after.writer.evictions, 0);
    let prepares = after.writer.prepares() - before.writer.prepares();
    let hits = after.writer.hits - before.writer.hits;
    assert!(prepares > 120 * 5, "measured a real workload: {prepares}");
    let ratio = hits as f64 / prepares as f64;
    eprintln!("steady-state writer prepares {prepares}, hits {hits}, ratio {ratio:.3}");
    assert!(
        ratio > 0.8,
        "writer hit ratio {ratio:.3} ({hits}/{prepares}); before {before:?} after {after:?}"
    );
    // The rows really landed: the cache served correct statements.
    assert_eq!(fixture.count("ingress_messages").await, 132);
}
