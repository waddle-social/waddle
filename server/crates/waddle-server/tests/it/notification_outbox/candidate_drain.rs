//! Exercise T1 persistence through the production candidate-drain entry point.

use std::time::Duration;

use crate::notification_outbox::ingress_support::IngressFixture;
use crate::notification_outbox::support::{
    bare, candidate, drain_deps_with_noop_activity, noop_activity_reader, register_push_target,
    settings_projection, target_named, StubRoomPolicy,
};
use waddle_server::db::DatabaseDriver;
use waddle_server::ingress_uow::{
    CanonicalMessageRepository, DbRetryClass, EffectIntentRepository, IngressUowError,
};
use waddle_server::notification_outbox::{
    DrainBatch, DrainScope, NoopDndReader, NotificationCandidate, NotificationOutboxError,
    NotificationOutboxStore,
};
use waddle_server::notification_settings_projection::NotificationSettingsProjectionStore;
use waddle_server::test_support::attach_notification_candidate_lineage_for_test;
use waddle_xmpp::ingress::{
    IngressEffectIntent, MessageKey, NotificationActivityMutation, NotificationCandidateOutcome,
    SemanticDigest,
};
use waddle_xmpp::push::InMemoryPushStore;
use waddle_xmpp::xep::xep0191::InMemoryBlockingStorage;

struct DrainDependencies {
    push: InMemoryPushStore,
    blocking: InMemoryBlockingStorage,
    settings: NotificationSettingsProjectionStore,
    room_policy: StubRoomPolicy,
}

impl DrainDependencies {
    async fn new(candidate: &NotificationCandidate) -> Self {
        let push = InMemoryPushStore::new();
        for node in ["node-one", "node-two"] {
            register_push_target(&push, candidate.recipient_bare_jid(), &target_named(node)).await;
        }
        Self {
            push,
            blocking: InMemoryBlockingStorage::new(),
            settings: settings_projection().await,
            room_policy: StubRoomPolicy::new(),
        }
    }

    async fn drain(
        &self,
        store: &NotificationOutboxStore,
    ) -> Result<usize, NotificationOutboxError> {
        store
            .drain_pending_candidates_into_outbox(
                &self.push,
                &self.blocking,
                &self.settings,
                drain_deps_with_noop_activity(
                    &self.room_policy,
                    &NoopDndReader,
                    noop_activity_reader(),
                ),
                &bare("push.example.com"),
                DrainBatch {
                    scope: DrainScope::All,
                    batch_size: 16,
                },
            )
            .await
    }
}

async fn attach_parent(fixture: &IngressFixture, candidate: &NotificationCandidate) -> MessageKey {
    let key = MessageKey::new();
    let intent = IngressEffectIntent::NotificationActivityPreview {
        owner: candidate.recipient_bare_jid().clone(),
        mutation: NotificationActivityMutation::NotificationCandidate {
            conversation: candidate.conversation_jid().clone(),
            archive_stanza_id: candidate.archive_stanza_id().clone(),
            outcome: NotificationCandidateOutcome::Inserted,
        },
    };
    let mut transaction = fixture.uow.begin().await.expect("canonical transaction");
    CanonicalMessageRepository::record_message(
        &mut transaction,
        key,
        &SemanticDigest::from_storage(1, [23; 32]).expect("digest"),
        None,
    )
    .await
    .expect("record parent");
    EffectIntentRepository::reconcile(&mut transaction, key, std::slice::from_ref(&intent), false)
        .await
        .expect("record notification intent");
    transaction.commit().await.expect("commit parent");
    attach_notification_candidate_lineage_for_test(
        &fixture.uow,
        key,
        &intent.semantic_key(),
        candidate,
    )
    .await
    .expect("attach candidate through owner path");
    key
}

async fn install_second_target_failure(fixture: &IngressFixture) {
    match fixture.db.driver() {
        DatabaseDriver::Sqlite => {
            fixture
                .execute(
                    "CREATE TRIGGER fail_second_t1_target BEFORE INSERT ON notification_outbox \
                 WHEN NEW.node = 'node-two' BEGIN SELECT RAISE(FAIL, 'fail second target'); END",
                    (),
                )
                .await;
        }
    }
}

async fn remove_second_target_failure(fixture: &IngressFixture) {
    match fixture.db.driver() {
        DatabaseDriver::Sqlite => {
            fixture
                .execute("DROP TRIGGER fail_second_t1_target", ())
                .await
        }
    }
}

async fn rollback_fanout_coalescing_and_late_parent(fixture: IngressFixture) {
    let outbox = NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("outbox");
    let first = candidate("drain-atomic-first");
    outbox
        .insert_candidate(&first)
        .await
        .expect("first candidate");
    attach_parent(&fixture, &first).await;
    let deps = DrainDependencies::new(&first).await;
    install_second_target_failure(&fixture).await;
    let error = deps
        .drain(&outbox)
        .await
        .expect_err("second target must fail");
    assert!(error.to_string().contains("fail second target"), "{error}");
    assert_eq!(fixture.count("notification_outbox").await, 0);
    assert_eq!(fixture.count("notification_outbox_lineage").await, 0);
    assert_eq!(
        fixture
            .count("notification_candidates WHERE outboxed_at_ms IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1
    );
    remove_second_target_failure(&fixture).await;
    assert_eq!(deps.drain(&outbox).await.expect("retry full fanout"), 1);
    assert_eq!(fixture.count("notification_outbox").await, 2);
    assert_eq!(
        fixture
            .count("notification_outbox_lineage WHERE settled_at_ms IS NULL")
            .await,
        2
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        2
    );

    let second = candidate("drain-atomic-second");
    outbox
        .insert_candidate(&second)
        .await
        .expect("second candidate");
    attach_parent(&fixture, &second).await;
    assert_eq!(
        deps.drain(&outbox)
            .await
            .expect("coalesce second candidate"),
        1
    );
    let jobs = outbox.pending_outbox_jobs().await.expect("coalesced jobs");
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().all(|job| job.message_count() == 2));
    assert_eq!(
        fixture
            .count("notification_outbox_lineage WHERE settled_at_ms IS NULL")
            .await,
        4
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        4
    );
    attach_parent(&fixture, &first).await;
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        6
    );
    drop(outbox);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_fanout_rollback_coalescing_and_late_parent() {
    rollback_fanout_coalescing_and_late_parent(IngressFixture::sqlite().await).await;
}

async fn malformed_candidate_disposition(fixture: IngressFixture) {
    let outbox = NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("outbox");
    let malformed = candidate("drain-malformed-parent");
    outbox
        .insert_candidate(&malformed)
        .await
        .expect("candidate");
    attach_parent(&fixture, &malformed).await;
    fixture
        .execute(
            "UPDATE notification_candidates SET sender_jid = ? WHERE stanza_id = ?",
            waddle_server::db_params!["invalid sender", "drain-malformed-parent"],
        )
        .await;
    let deps = DrainDependencies::new(&malformed).await;
    assert_eq!(
        deps.drain(&outbox)
            .await
            .expect("discard malformed candidate"),
        0
    );
    assert_eq!(
        fixture
            .count("notification_candidates WHERE outboxed_at_ms IS NOT NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        0
    );
    assert_eq!(fixture.count("notification_outbox").await, 0);

    let bad_id = candidate("drain-malformed-id");
    outbox
        .insert_candidate(&bad_id)
        .await
        .expect("candidate with bad id");
    attach_parent(&fixture, &bad_id).await;
    fixture.execute("UPDATE notification_candidates SET sender_jid = ?, delivery_id = ? WHERE stanza_id = ?",
        waddle_server::db_params!["invalid sender", "not-a-uuid", "drain-malformed-id"]).await;
    assert!(matches!(
        deps.drain(&outbox).await,
        Err(NotificationOutboxError::InvalidDeliveryIdentity)
    ));
    assert_eq!(
        fixture
            .count("notification_candidates WHERE outboxed_at_ms IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1
    );
    drop(outbox);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_malformed_candidate_settles_valid_identity_and_rejects_invalid_id() {
    malformed_candidate_disposition(IngressFixture::sqlite().await).await;
}

async fn foundation_absent_drain(database: waddle_server::db::Database) {
    let outbox = NotificationOutboxStore::try_new(database.clone())
        .await
        .expect("standalone outbox");
    let query = match database.driver() {
        DatabaseDriver::Sqlite => "SELECT NOT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ingress_effect_descendants')",
    };
    let mut rows = database
        .guard()
        .await
        .expect("foundation probe")
        .query(query, ())
        .await
        .expect("probe foundation");
    let absent: bool = rows
        .next()
        .await
        .expect("probe row")
        .expect("exists")
        .get(0)
        .expect("absent");
    assert!(absent, "control must exercise a Foundation-absent store");
    drop(rows);
    let item = candidate("standalone-no-foundation");
    outbox.insert_candidate(&item).await.expect("candidate");
    let deps = DrainDependencies::new(&item).await;
    assert_eq!(deps.drain(&outbox).await.expect("standalone drain"), 1);
    assert_eq!(outbox.pending_outbox_jobs().await.expect("jobs").len(), 2);
}

#[tokio::test]
async fn sqlite_foundation_absent_standalone_drain() {
    let database = waddle_server::db::Database::in_memory("t1-no-foundation")
        .await
        .expect("database");
    foundation_absent_drain(database).await;
}

async fn exhausted_policy_settles_candidate(fixture: IngressFixture) {
    let outbox = NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("outbox");
    let item = candidate("drain-exhausted-policy");
    outbox.insert_candidate(&item).await.expect("candidate");
    attach_parent(&fixture, &item).await;
    fixture
        .execute(
            "UPDATE notification_candidates SET policy_error_count = 47 WHERE stanza_id = ?",
            waddle_server::db_params!["drain-exhausted-policy"],
        )
        .await;
    let deps = DrainDependencies::new(&item).await;
    let outcome = outbox
        .drain_pending_candidates_into_outbox(
            &deps.push,
            &crate::notification_outbox::support::FailingBlockingStorage,
            &deps.settings,
            drain_deps_with_noop_activity(
                &deps.room_policy,
                &NoopDndReader,
                noop_activity_reader(),
            ),
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 16,
            },
        )
        .await
        .expect("terminal policy disposition");
    assert_eq!(outcome, 1);
    assert_eq!(fixture.count("notification_candidates WHERE policy_error_count = 48 AND outboxed_at_ms IS NOT NULL AND suppressed_reason = 'policy_retries_exhausted'").await, 1);
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        0
    );
    assert_eq!(fixture.count("notification_outbox").await, 0);
    drop(outbox);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_exhausted_policy_settles_candidate_ancestry() {
    exhausted_policy_settles_candidate(IngressFixture::sqlite().await).await;
}
