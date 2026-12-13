//! Outbox claim/publish lifecycle: claiming, retries, stale claims, coalescing after claim, pruning.
//!
//! Extracted from the former inline `mod tests` in `src/notification_outbox.rs`.

use crate::notification_outbox::calls::call_candidate;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::notification_outbox::support::{
    bare, candidate, drain_deps_with_noop_activity, enqueue_jobs_for_test,
    failed_outbox_jobs_count, groupchat_candidate_for, inbox_with_unread, noop_activity_reader,
    register_push_target, settings_projection, store, target, target_named, FailingBlockingStorage,
    StubRoomPolicy, TestStore,
};
use crate::notification_outbox::suppression::opt_in_rich_payload;
use jid::Jid;
use opentelemetry::trace::TraceContextExt;
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use waddle_server::db::Database;
use waddle_server::notification_outbox::{
    DrainBatch, DrainScope, NoopDndReader, NotificationCandidate, NotificationClass,
    NotificationOutboxJob, NotificationOutboxPublishOutcome, NotificationOutboxStatus,
    NotificationOutboxStore, NotificationOutboxTarget, PushDisplayNameRequest,
    PushDisplayNameResolver, PushServiceNodeName, RemotePushPublication, RemotePushPublishOutcome,
    RemotePushPublisher, WADDLE_PUSH_CONTEXT_NS,
};
use waddle_xmpp::push::names::{DisplayName, PushNames, NS_PUSH_NAMES};
use waddle_xmpp::push::PushSubscriptionStore;

#[tokio::test]
async fn calls_only_claim_skips_older_queued_and_stale_dm_jobs() {
    let store = store().await;
    let target = target();
    enqueue_jobs_for_test(
        &store,
        &candidate("older-dm"),
        std::slice::from_ref(&target),
    )
    .await;
    store
        .execute("UPDATE notification_outbox SET created_at_ms = 1", ())
        .await
        .expect("make the DM older than the call");
    enqueue_jobs_for_test(
        &store,
        &call_candidate("newer-call", "session", false),
        &[target],
    )
    .await;

    let calls = store
        .claim_due_outbox_jobs(DrainScope::CallsOnly, 1)
        .await
        .expect("claim due calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].class(), NotificationClass::Call);

    let jobs = store.pending_outbox_jobs().await.expect("pending jobs");
    let dm = jobs
        .iter()
        .find(|job| job.class() == NotificationClass::DirectMessage)
        .expect("older DM still present");
    assert_eq!(dm.status(), NotificationOutboxStatus::Queued);
    assert!(dm.claim_token().is_none());

    let jobs = store
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("claim due jobs");
    assert_eq!(jobs.len(), 1);
    let dm_claim = &jobs[0];
    assert_eq!(dm_claim.job_id(), dm.job_id());
    assert_eq!(dm_claim.status(), NotificationOutboxStatus::InProgress);
    store
        .execute(
            "UPDATE notification_outbox SET claimed_at_ms = 1 WHERE job_id = ?",
            waddle_server::db_params![dm_claim.job_id().as_str()],
        )
        .await
        .expect("expire the DM claim");

    assert!(store
        .claim_due_outbox_jobs(DrainScope::CallsOnly, 1)
        .await
        .expect("check for due calls")
        .is_empty());
    let jobs = store.pending_outbox_jobs().await.expect("pending jobs");
    let dm = jobs
        .iter()
        .find(|job| job.job_id() == dm_claim.job_id())
        .expect("stale DM still present");
    assert_eq!(dm.status(), NotificationOutboxStatus::InProgress);
    assert_eq!(dm.claim_token(), dm_claim.claim_token());
    assert_eq!(dm.attempt_count(), dm_claim.attempt_count());
}

#[tokio::test(flavor = "current_thread")]
async fn notification_publish_attempt_exports_identity_outcome_and_parent() {
    let spans = waddle_xmpp::telemetry::test_support::acquire_spans();
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("archive-span"), &[foreign_target()]).await;
    let job_id = store.pending_outbox_jobs().await.expect("jobs")[0]
        .job_id()
        .as_str()
        .to_owned();
    let push_service = waddle_server::push_service::DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-span").await.expect("database"),
        b"waddle-push-service-test-secret-key",
    )
    .await
    .expect("push service");
    let push_store = waddle_xmpp::push::InMemoryPushStore::new();
    let inbox = inbox_with_unread(&bare("alice@example.com"), &bare("bob@example.com"), 1).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    // Read the parent's context up front: work spawned under it can hold
    // the span open past the assertions, so its export cannot be awaited.
    let parent = tracing::info_span!("notification.publish.test.parent");
    let parent_context = parent.context().span().span_context().clone();
    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1,
            },
        )
        .instrument(parent)
        .await
        .expect("drain");
    assert!(matches!(
        outcomes.as_slice(),
        [NotificationOutboxPublishOutcome::Failed { .. }]
    ));
    let exported = spans.exported();
    let attempt = exported
        .iter()
        .find(|span| span.name == "notification.job.publish")
        .expect("publish attempt span exports");
    assert_eq!(attempt.span_context.trace_id(), parent_context.trace_id());
    assert_eq!(attempt.parent_span_id, parent_context.span_id());
    assert_eq!(
        spans.attribute_of("notification.job.publish", "job_id"),
        Some(job_id)
    );
    assert_eq!(
        spans
            .attribute_of("notification.job.publish", "outcome")
            .as_deref(),
        Some("failed")
    );
}

fn foreign_target() -> NotificationOutboxTarget {
    NotificationOutboxTarget::new(
        bare("push-provider.example.com"),
        PushServiceNodeName::try_new("web-node").expect("node"),
    )
}

async fn reclaim_stale_job(store: &TestStore) -> (NotificationOutboxJob, NotificationOutboxJob) {
    let stale_claim = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    expire_claim_into_backoff(store, &stale_claim, 3_750, 6_250).await;
    store
        .execute(
            "UPDATE notification_outbox SET next_attempt_at_ms = 1 WHERE job_id = ?",
            waddle_server::db_params![stale_claim.job_id().as_str()],
        )
        .await
        .expect("advance retry deadline");
    let fresh_claim = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("reclaim")
        .into_iter()
        .next()
        .expect("reclaimed job");
    assert_ne!(fresh_claim.claim_token(), stale_claim.claim_token());
    assert_eq!(fresh_claim.attempt_count(), stale_claim.attempt_count() + 1);
    (stale_claim, fresh_claim)
}

async fn expire_claim_into_backoff(
    store: &TestStore,
    job: &NotificationOutboxJob,
    minimum_delay_ms: i64,
    maximum_delay_ms: i64,
) {
    // Epoch-adjacent timestamp is unconditionally older than the claim timeout.
    store
        .execute(
            "UPDATE notification_outbox SET claimed_at_ms = 1 WHERE job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("expire claim");
    let before = waddle_server::time::now_ms();
    assert!(store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("schedule expired claim retry")
        .is_empty());
    let after = waddle_server::time::now_ms();
    let mut rows = store
        .query(
            "SELECT status, attempt_count, next_attempt_at_ms, claim_token, claimed_at_ms FROM notification_outbox WHERE job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("persisted retry");
    let row = rows.next().await.expect("row").expect("job");
    assert_eq!(row.get::<String>(0).expect("status"), "queued");
    assert_eq!(
        row.get::<i64>(1).expect("attempts"),
        job.attempt_count() + 1
    );
    let deadline = row.get::<i64>(2).expect("deadline");
    assert!(deadline >= before + minimum_delay_ms && deadline <= after + maximum_delay_ms);
    assert!(row.get::<Option<String>>(3).expect("token").is_none());
    assert!(row.get::<Option<i64>>(4).expect("claim time").is_none());
    drop(rows);
    assert!(store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("backoff prevents early claim")
        .is_empty());
}

struct FailingPushStore;

impl waddle_xmpp::push::PushSubscriptionStore for FailingPushStore {
    fn register(
        &self,
        _sub: waddle_xmpp::push::PushSubscription,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), waddle_xmpp::push::PushError>> + Send + '_>,
    > {
        Box::pin(std::future::ready(Ok(())))
    }

    fn remove(
        &self,
        _user_jid: &str,
        _service_jid: &str,
        _node: Option<&str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), waddle_xmpp::push::PushError>> + Send + '_>,
    > {
        Box::pin(std::future::ready(Ok(())))
    }

    fn get_for_user(
        &self,
        _user_jid: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Vec<waddle_xmpp::push::PushSubscription>,
                        waddle_xmpp::push::PushError,
                    >,
                > + Send
                + '_,
        >,
    > {
        Box::pin(std::future::ready(Err(
            waddle_xmpp::push::PushError::StorageError("registration store unavailable".into()),
        )))
    }
}

#[tokio::test]
async fn claimed_outbox_job_builds_stable_xep0357_pubsub_item() {
    let store = store().await;
    let target = target();
    let candidate = candidate("archive-1");
    enqueue_jobs_for_test(&store, &candidate, &[target]).await;

    let jobs = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status(), NotificationOutboxStatus::InProgress);
    let item = jobs[0].to_xep0357_pubsub_item();
    assert_eq!(item.id.as_deref(), Some(jobs[0].job_id().as_str()));
    let payload = item.payload.expect("payload");
    assert!(payload.is("notification", waddle_xmpp::xep::xep0357::NS_PUSH));
    // #779: the context carries the originating message's XEP-0359
    // stanza-id (the SW dedup key) while the pubsub item id above
    // stays the job id (coalesce/idempotency stability).
    let context = payload
        .children()
        .find(|child| child.is("context", WADDLE_PUSH_CONTEXT_NS))
        .expect("waddle context");
    assert_eq!(context.attr("stanza-id"), Some("archive-1"));
    // Item construction proves stable protocol identity only: it performs
    // no durable Push Service acceptance and no provider request.
    let recipient = bare("alice@example.com");
    let (push_service, _, target) = first_party_push_setup(&recipient).await;
    assert!(push_service
        .queued_publish_jobs()
        .await
        .expect("queue")
        .is_empty());
    assert!(push_service
        .delivery_attempts_for_node(target.node().as_str())
        .await
        .expect("provider attempts")
        .is_empty());
    assert_eq!(
        store.pending_outbox_jobs().await.expect("outbox")[0].status(),
        NotificationOutboxStatus::InProgress
    );
}

#[derive(Default)]
struct ChangingNames(AtomicUsize);

#[async_trait::async_trait]
impl PushDisplayNameResolver for ChangingNames {
    async fn resolve(&self, request: PushDisplayNameRequest<'_>) -> PushNames {
        assert_eq!(request.recipient, &bare("alice@example.com"));
        assert_eq!(request.conversation, &request.sender.to_bare());
        if request.class.is_room() {
            assert_eq!(
                request.archive_stanza_id.as_ref().map(|id| id.as_str()),
                Some("archive-first")
            );
        }
        let name = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            "Bob Before"
        } else {
            "Bob After"
        };
        PushNames {
            sender: DisplayName::parse(name),
            room: if request.class.is_room() {
                DisplayName::parse("General")
            } else {
                None
            },
        }
    }
}

#[tokio::test]
async fn lost_acceptance_reply_replays_frozen_payload_without_coalescing_new_work() {
    assert_frozen_names_on_retry(
        candidate("archive-first"),
        candidate("archive-second"),
        None,
    )
    .await;
}

#[tokio::test]
async fn room_publish_retries_with_both_frozen_display_names() {
    let room = bare("room@conference.example.com");
    let message = |id| {
        groupchat_candidate_for(
            &bare("alice@example.com"),
            &room,
            "room@conference.example.com/bob".parse().expect("occupant"),
            id,
            NotificationClass::PersonalMention,
        )
    };
    assert_frozen_names_on_retry(
        message("archive-first"),
        message("archive-second"),
        Some("General"),
    )
    .await;
}

async fn assert_frozen_names_on_retry(
    first: NotificationCandidate,
    second: NotificationCandidate,
    expected_room_name: Option<&str>,
) {
    let store = store().await;
    let recipient = first.recipient_bare_jid().clone();
    let conversation = first.conversation_jid();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let names = Arc::new(ChangingNames::default());
    assert!(store.attach_push_display_names(names.clone()));
    let projection = settings_projection().await;
    opt_in_rich_payload(&projection, &recipient, conversation).await;
    store.insert_candidate(&first).await.expect("candidate");
    store
        .drain_pending_candidates_into_outbox(
            &push_store,
            &blocking,
            &projection,
            drain_deps_with_noop_activity(
                &StubRoomPolicy::new(),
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
        .expect("drain opted-in candidate");
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .remove(0);
    let inbox = inbox_with_unread(&recipient, conversation, 2).await;
    store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("durable queue acceptance");
    // The downstream accepted, but the upstream failed to observe the reply.
    store
        .execute(
            "UPDATE notification_outbox SET status = ?, published_at_ms = NULL WHERE job_id = ?",
            waddle_server::db_params!["queued", claimed.job_id().as_str()],
        )
        .await
        .expect("lost reply");
    enqueue_jobs_for_test(&store, &second, &[target]).await;
    let mut jobs = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("reclaim");
    assert_eq!(
        jobs.len(),
        2,
        "new work must not mutate the already approved delivery"
    );
    let retry = jobs.remove(
        jobs.iter()
            .position(|job| job.job_id() == claimed.job_id())
            .expect("same identity"),
    );
    assert_eq!(retry.message_count(), 1);
    let replacement = PushNames {
        sender: DisplayName::parse("Bob After"),
        room: None,
    };
    let original = retry.to_xep0357_pubsub_item_with_count(99, Some(&replacement));
    let approved_payload = original.payload.as_ref().expect("frozen payload");
    let approved_names = approved_payload
        .get_child("names", NS_PUSH_NAMES)
        .expect("frozen names");
    assert_eq!(
        approved_names
            .get_child("sender", NS_PUSH_NAMES)
            .expect("sender")
            .text(),
        "Bob Before"
    );
    assert_eq!(
        approved_names
            .get_child("room", NS_PUSH_NAMES)
            .map(minidom::Element::text)
            .as_deref(),
        expected_room_name
    );
    let kind = match expected_room_name {
        Some(_) => waddle_xmpp::inbox::ConversationKind::MucRoom,
        None => waddle_xmpp::inbox::ConversationKind::Direct,
    };
    let read_inbox = inbox_with_read_entry(&recipient, conversation, kind).await;
    assert!(
        matches!(
            store
                .publish_claimed_job(
                    &retry,
                    &push_service,
                    &push_store,
                    &read_inbox,
                    &blocking,
                    &bare("push.example.com")
                )
                .await
                .expect("retry"),
            NotificationOutboxPublishOutcome::Published { .. }
        ),
        "approved payload must remain replayable after unread changes"
    );
    let accepted = push_service
        .queued_publish_jobs()
        .await
        .expect("accepted jobs");
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].item_id(), claimed.job_id().as_str());
    let db = push_service.database();
    let conn = db.guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT payload_xml FROM push_publish_jobs WHERE item_id = ?",
            waddle_server::db_params![claimed.job_id().as_str()],
        )
        .await
        .expect("payload");
    let payload: String = rows
        .next()
        .await
        .expect("row")
        .expect("accepted")
        .get(0)
        .expect("payload");
    assert_eq!(payload, String::from(approved_payload));
    assert_eq!(names.0.load(Ordering::SeqCst), 1);
    assert!(
        push_service
            .delivery_attempts_for_node(retry.node().as_str())
            .await
            .expect("provider attempts")
            .is_empty(),
        "durable queue acceptance is not provider acceptance"
    );
}

struct DelayedDisplayNames {
    delay: Option<Duration>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl PushDisplayNameResolver for DelayedDisplayNames {
    async fn resolve(&self, _request: PushDisplayNameRequest<'_>) -> PushNames {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(delay) = self.delay else {
            return std::future::pending().await;
        };
        tokio::time::sleep(delay).await;
        PushNames {
            sender: DisplayName::parse("Bob Builder"),
            room: DisplayName::parse("General"),
        }
    }
}

#[tokio::test]
async fn display_names_fill_a_fast_batch_beyond_the_old_shared_budget() {
    let (lookups, named, _) =
        publish_with_delayed_display_names(40, Some(Duration::from_millis(15))).await;
    assert_eq!(lookups, 40);
    assert_eq!(named, 40);
}

#[tokio::test]
async fn display_name_timeout_skips_remaining_lookups_in_the_drain() {
    let (lookups, named, elapsed) = publish_with_delayed_display_names(2, None).await;
    assert_eq!(lookups, 1);
    assert_eq!(named, 0);
    assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
}

#[tokio::test]
async fn display_name_pass_ceiling_skips_remaining_lookups() {
    let (lookups, named, elapsed) =
        publish_with_delayed_display_names(48, Some(Duration::from_millis(120))).await;
    // Only time inside lookups is charged: five seconds buys at most 41
    // lookups of 120 ms, fewer when a loaded machine stretches them, and
    // the one that runs out of budget is cut short.
    assert!((20..=42).contains(&lookups), "{lookups} lookups");
    assert!(
        (lookups - 1..=lookups).contains(&named),
        "{named} named jobs"
    );
    assert!(elapsed >= Duration::from_secs(4), "{elapsed:?}");
}

async fn publish_with_delayed_display_names(
    job_count: usize,
    delay: Option<Duration>,
) -> (usize, usize, Duration) {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let (push_service, push_store, _) = first_party_push_setup(&recipient).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let inbox = waddle_xmpp::inbox::storage::InMemoryInboxStorage::new();
    let names = Arc::new(DelayedDisplayNames {
        delay,
        calls: AtomicUsize::new(0),
    });
    assert!(store.attach_push_display_names(names.clone()));
    let projection = settings_projection().await;
    for i in 0..job_count {
        let room = bare(&format!("room-{i}@conference.example.com"));
        let sender = format!("{room}/bob").parse().expect("room occupant");
        opt_in_rich_payload(&projection, &recipient, &room).await;
        store
            .insert_candidate(&groupchat_candidate_for(
                &recipient,
                &room,
                sender,
                &format!("archive-message-{i}"),
                NotificationClass::PersonalMention,
            ))
            .await
            .expect("candidate");
    }
    let batch = DrainBatch {
        scope: DrainScope::All,
        batch_size: job_count,
    };
    let service = bare("push.example.com");
    store
        .drain_pending_candidates_into_outbox(
            &push_store,
            &blocking,
            &projection,
            drain_deps_with_noop_activity(
                &StubRoomPolicy::new(),
                &NoopDndReader,
                noop_activity_reader(),
            ),
            &service,
            batch,
        )
        .await
        .expect("drain opted-in candidates");
    let start = tokio::time::Instant::now();
    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &service,
            batch,
        )
        .await
        .expect("publish all jobs");
    let elapsed = start.elapsed();
    assert_eq!(outcomes.len(), job_count);
    assert!(outcomes
        .iter()
        .all(|outcome| matches!(outcome, NotificationOutboxPublishOutcome::Published { .. })));
    let mut rows = crate::notification_outbox::support::db_query(
        &push_service.database(),
        "SELECT payload_xml FROM push_publish_jobs",
        (),
    )
    .await
    .expect("queued push payloads");
    let mut published = 0;
    let mut named = 0;
    while let Some(row) = rows.next().await.expect("next payload") {
        published += 1;
        let xml: String = row.get(0).expect("payload XML");
        let payload: minidom::Element = xml.parse().expect("notification");
        if let Some(names) = payload.get_child("names", NS_PUSH_NAMES) {
            named += 1;
            assert_eq!(
                names
                    .get_child("sender", NS_PUSH_NAMES)
                    .expect("sender")
                    .text(),
                "Bob Builder"
            );
            assert_eq!(
                names.get_child("room", NS_PUSH_NAMES).expect("room").text(),
                "General"
            );
        }
    }
    assert_eq!(published, job_count);
    (names.calls.load(Ordering::SeqCst), named, elapsed)
}

// #779: coalescing must keep the context's stanza-id pointing at the
// LATEST message merged into the job — that is the id the foreground
// tab most recently posted to the SW dedup store.
#[tokio::test]
async fn coalesced_job_context_names_latest_stanza_id() {
    let store = store().await;
    let target = target();
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-first"),
        std::slice::from_ref(&target),
    )
    .await;
    enqueue_jobs_for_test(&store, &candidate("archive-second"), &[target]).await;

    let jobs = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].message_count(), 2, "coalesced into one job");
    let payload = jobs[0].to_xep0357_pubsub_item().payload.expect("payload");
    let context = payload
        .children()
        .find(|child| child.is("context", WADDLE_PUSH_CONTEXT_NS))
        .expect("waddle context");
    assert_eq!(
        context.attr("stanza-id"),
        Some("archive-second"),
        "merge must overwrite the context with the newest candidate's stanza-id"
    );
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_malformed_sender_set_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("archive-malformed-claim"), &[target()]).await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jid = ?, sender_jids = ?",
            waddle_server::db_params!["bob@example.com", "[]"],
        )
        .await
        .expect("make queued job malformed");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_empty_sender_without_conversation_fallback() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-empty-sender-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jid = ?, sender_jids = ?",
            waddle_server::db_params!["", "[]"],
        )
        .await
        .expect("make queued job sender provenance empty");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_malformed_sender_jids_json_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-malformed-json-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jid = ?, sender_jids = ?",
            waddle_server::db_params!["bob@example.com/test-resource", "not-json"],
        )
        .await
        .expect("make queued job sender_jids malformed");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_sender_set_missing_scalar_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-missing-scalar-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jids = ?",
            waddle_server::db_params!["[\"bob@example.com/laptop\"]"],
        )
        .await
        .expect("make queued job sender_jids omit scalar sender");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_semantically_invalid_sender_jids_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-invalid-sender-jids-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jid = ?, sender_jids = ?",
            waddle_server::db_params![
                "bob@example.com/test-resource",
                "[\"carol@example.com/phone\"]"
            ],
        )
        .await
        .expect("make queued job sender_jids semantically invalid");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_mismatched_scalar_sender_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-invalid-scalar-sender-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET sender_jid = ?",
            waddle_server::db_params!["carol@example.com/phone"],
        )
        .await
        .expect("make queued job scalar sender invalid");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn claim_due_outbox_jobs_fails_malformed_context_before_publish() {
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-malformed-context-claim"),
        &[target()],
    )
    .await;
    store
        .execute(
            "UPDATE notification_outbox SET context_xml = ?",
            waddle_server::db_params!["<context"],
        )
        .await
        .expect("make queued job context malformed");

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");

    assert!(claimed.is_empty());
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    assert!(store
        .pending_outbox_jobs()
        .await
        .expect("pending jobs")
        .is_empty());
}

#[tokio::test]
async fn stale_in_progress_outbox_job_is_claimable_again() {
    let store = store().await;
    let target = target();
    let candidate = candidate("archive-1");
    enqueue_jobs_for_test(&store, &candidate, &[target]).await;

    let first_claim = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("first claim");
    assert_eq!(first_claim.len(), 1);
    let immediate_claim = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("immediate claim");
    assert!(immediate_claim.is_empty());

    expire_claim_into_backoff(&store, &first_claim[0], 3_750, 6_250).await;
    store
        .execute(
            "UPDATE notification_outbox SET next_attempt_at_ms = 1 WHERE job_id = ?",
            waddle_server::db_params![first_claim[0].job_id().as_str()],
        )
        .await
        .expect("advance retry deadline");

    let reclaimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("reclaim");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].job_id(), first_claim[0].job_id());
    assert_eq!(reclaimed[0].status(), NotificationOutboxStatus::InProgress);
    assert_eq!(reclaimed[0].attempt_count(), 1);
    assert_ne!(reclaimed[0].claim_token(), first_claim[0].claim_token());
}

#[tokio::test]
async fn stale_claim_does_not_enqueue_push_service_publish_job() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let push_service = waddle_server::push_service::DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-service").await.unwrap(),
        b"waddle-push-service-test-secret-key",
    )
    .await
    .expect("push service");
    waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
        push_service.database(),
    )
    .await
    .expect("push registration schema");
    let push_node = push_service
        .ensure_node(&recipient, "web")
        .await
        .expect("push node");
    push_service
        .upsert_device(
            &recipient,
            waddle_server::push_service::PushDeviceRegistration::new(
                "web-1",
                push_node.node(),
                waddle_server::push_service::PushDevicePlatform::Web,
                "test",
            ),
        )
        .await
        .expect("push device");
    push_service
        .register_first_party_node_for_owner(&recipient, "push.example.com", push_node.node(), None)
        .await
        .expect("first-party registration");
    let push_store = waddle_xmpp::push::InMemoryPushStore::new();
    push_store
        .register(waddle_xmpp::push::PushSubscription {
            user_jid: recipient.to_string(),
            service_jid: "push.example.com".to_string(),
            node: Some(push_node.node().to_string()),
            publish_options: None,
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("xep0357 registration");
    let target = NotificationOutboxTarget::new(
        bare("push.example.com"),
        PushServiceNodeName::try_new(push_node.node()).expect("push node target"),
    );
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-1"),
        std::slice::from_ref(&target),
    )
    .await;
    let (stale_claim, fresh_claim) = reclaim_stale_job(&store).await;
    let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 1).await;

    let outcome = store
        .publish_claimed_job(
            &stale_claim,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("stale publish");

    assert!(matches!(
        outcome,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    ));
    assert!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .is_empty(),
        "stale claims must not enqueue durable Push Service publish jobs"
    );
    let pending = store.pending_outbox_jobs().await.expect("pending jobs");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].claim_token(), fresh_claim.claim_token());
}

/// Full first-party Push Service setup (node, device, first-party +
/// XEP-0357 registrations) for tests that drive `publish_claimed_job`
/// end-to-end. Returns the push service store, the subscription
/// store, and an outbox target aimed at the provisioned node.
async fn first_party_push_setup(
    recipient: &jid::BareJid,
) -> (
    waddle_server::push_service::DatabasePushServiceStore,
    waddle_xmpp::push::InMemoryPushStore,
    NotificationOutboxTarget,
) {
    let push_service = waddle_server::push_service::DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-service").await.unwrap(),
        b"waddle-push-service-test-secret-key",
    )
    .await
    .expect("push service");
    waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
        push_service.database(),
    )
    .await
    .expect("push registration schema");
    let push_node = push_service
        .ensure_node(recipient, "web")
        .await
        .expect("push node");
    push_service
        .upsert_device(
            recipient,
            waddle_server::push_service::PushDeviceRegistration::new(
                "web-1",
                push_node.node(),
                waddle_server::push_service::PushDevicePlatform::Web,
                "test",
            ),
        )
        .await
        .expect("push device");
    push_service
        .register_first_party_node_for_owner(recipient, "push.example.com", push_node.node(), None)
        .await
        .expect("first-party registration");
    let push_store = waddle_xmpp::push::InMemoryPushStore::new();
    push_store
        .register(waddle_xmpp::push::PushSubscription {
            user_jid: recipient.to_string(),
            service_jid: "push.example.com".to_string(),
            node: Some(push_node.node().to_string()),
            publish_options: None,
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("xep0357 registration");
    let target = NotificationOutboxTarget::new(
        bare("push.example.com"),
        PushServiceNodeName::try_new(push_node.node()).expect("push node target"),
    );
    (push_service, push_store, target)
}

/// Inbox with one entry for `conversation` whose unread count is 0 —
/// the positive "recipient read it" signal (#1126 suppression
/// requires the entry to EXIST; absence means "no information").
async fn inbox_with_read_entry(
    recipient: &jid::BareJid,
    conversation: &jid::BareJid,
    kind: waddle_xmpp::inbox::ConversationKind,
) -> waddle_xmpp::inbox::storage::InMemoryInboxStorage {
    use waddle_xmpp::inbox::storage::InboxStorage as _;
    let inbox = waddle_xmpp::inbox::storage::InMemoryInboxStorage::new();
    inbox
        .upsert(
            recipient,
            waddle_xmpp::inbox::InboxEntry::new(
                conversation.clone(),
                kind,
                "archive-read".to_string(),
                1,
            ),
            false,
        )
        .await
        .expect("upsert read entry");
    inbox
}

async fn enqueue_rich_message(
    store: &NotificationOutboxStore,
    push_store: &dyn PushSubscriptionStore,
    message: &NotificationCandidate,
) {
    let projection = settings_projection().await;
    opt_in_rich_payload(
        &projection,
        message.recipient_bare_jid(),
        message.conversation_jid(),
    )
    .await;
    store.insert_candidate(message).await.expect("candidate");
    store
        .drain_pending_candidates_into_outbox(
            push_store,
            &waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new(),
            &projection,
            drain_deps_with_noop_activity(
                &StubRoomPolicy::new(),
                &NoopDndReader,
                noop_activity_reader(),
            ),
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1,
            },
        )
        .await
        .expect("drain opted-in candidate");
}

// The first route refuses the publication after cancellation has run,
// so the next attempt can and must discard the old frozen preview.
struct RetractBeforeRefusal(NotificationOutboxStore);

#[async_trait::async_trait]
impl RemotePushPublisher for RetractBeforeRefusal {
    async fn publish(&self, publication: RemotePushPublication) -> RemotePushPublishOutcome {
        let payload = String::from(&publication.item.payload.expect("push payload"));
        if publication.attempt == 0 {
            assert!(payload.contains("withdrawn preview"));
            let original = candidate("withdrawn");
            self.0
                .cancel_retracted_message(original.conversation_jid(), original.archive_stanza_id())
                .await
                .expect("retract before refusal");
            RemotePushPublishOutcome::Refused
        } else {
            assert!(
                !payload.contains("last-message-body"),
                "stale preview on retry: {payload}"
            );
            RemotePushPublishOutcome::Accepted
        }
    }
}

#[tokio::test]
async fn dm_retraction_during_refused_publish_scrubs_mixed_retry() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let conversation = bare("bob@example.com");
    let (push_service, _, _) = first_party_push_setup(&recipient).await;
    let push_store = waddle_xmpp::push::InMemoryPushStore::new();
    register_push_target(&push_store, &recipient, &foreign_target()).await;
    let canceller = NotificationOutboxStore::try_new(store.db.clone())
        .await
        .expect("canceller");
    assert!(store.attach_remote_publisher(Arc::new(RetractBeforeRefusal(canceller))));
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let inbox = inbox_with_unread(&recipient, &conversation, 2).await;
    let batch = DrainBatch {
        scope: DrainScope::All,
        batch_size: 2,
    };
    let service = bare("push.example.com");
    for (id, body) in [("live", "still here"), ("withdrawn", "withdrawn preview")] {
        let message = candidate(id).with_last_message_body(Some(body.to_owned()));
        enqueue_rich_message(&store, &push_store, &message).await;
    }
    let publish = || {
        store.drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &service,
            batch,
        )
    };
    assert!(matches!(
        publish().await.expect("refusal").as_slice(),
        [NotificationOutboxPublishOutcome::RetryScheduled { .. }]
    ));
    store
        .execute("UPDATE notification_outbox SET next_attempt_at_ms = 1", ())
        .await
        .expect("advance retry deadline");
    assert!(matches!(
        publish().await.expect("retry").as_slice(),
        [NotificationOutboxPublishOutcome::Published { .. }]
    ));
}

// The resolver runs during publication, after the worker has looked up
// eligibility but before it commits its first queue invocation.
struct RetractDuringPublish(NotificationOutboxStore);

#[async_trait::async_trait]
impl PushDisplayNameResolver for RetractDuringPublish {
    async fn resolve(&self, request: PushDisplayNameRequest<'_>) -> PushNames {
        self.0
            .cancel_retracted_message(
                request.conversation,
                &request.archive_stanza_id.expect("room-assigned archive ID"),
            )
            .await
            .expect("moderate the room message during publication");
        PushNames::default()
    }
}

#[tokio::test]
async fn room_retraction_during_publication_suppresses_the_only_message() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let room = bare("room@conference.example.com");
    let (push_service, push_store, _) = first_party_push_setup(&recipient).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let moderator = NotificationOutboxStore::try_new(store.db.clone())
        .await
        .expect("moderator");
    assert!(store.attach_push_display_names(Arc::new(RetractDuringPublish(moderator))));
    let message = groupchat_candidate_for(
        &recipient,
        &room,
        "room@conference.example.com/bob".parse().expect("occupant"),
        "room-archive-id",
        NotificationClass::PersonalMention,
    )
    .with_last_message_body(Some("withdrawn preview".to_owned()));
    enqueue_rich_message(&store, &push_store, &message).await;
    let batch = DrainBatch {
        scope: DrainScope::All,
        batch_size: 1,
    };
    let service = bare("push.example.com");
    let inbox = waddle_xmpp::inbox::storage::InMemoryInboxStorage::new();
    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &service,
            batch,
        )
        .await
        .expect("publish");
    assert!(
        matches!(
            outcomes.as_slice(),
            [NotificationOutboxPublishOutcome::Suppressed {
                message_retracted: true,
                ..
            }]
        ),
        "the sole message was moderated during publication: {outcomes:?}"
    );
    assert!(push_service
        .queued_publish_jobs()
        .await
        .expect("queue")
        .is_empty());
}

// XEP-0424 / XEP-0425: a job whose only message was retracted before the
// push service accepted it is dropped, even while the row is still unread;
// a job that also announces a live message still publishes.
#[tokio::test]
async fn job_of_only_retracted_messages_is_suppressed_not_published() {
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    for (live_sibling, cancellation_pending) in [(false, false), (true, false), (false, true)] {
        let store = store().await;
        let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
        enqueue_jobs_for_test(
            &store,
            &candidate("archive-1"),
            std::slice::from_ref(&target),
        )
        .await;
        if live_sibling {
            enqueue_jobs_for_test(&store, &candidate("archive-2"), &[target]).await;
        }
        if cancellation_pending {
            // MAM committed the tombstone. Its notification effect has not run yet.
            store.execute(
                r#"INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, archive_seq, rich_payload)
                   VALUES ('archive-1', 'alice@example.com', '2026-01-01T00:00:00Z',
                           'bob@example.com/phone', 'alice@example.com', 1,
                           '{"payload":{"Tombstone":{"stamp":"2026-01-01T00:00:01Z","retraction_id":"withdrawn"}}}')"#,
                (),
            ).await.expect("committed retraction");
        } else {
            store
                .cancel_retracted_message(
                    &bare("bob@example.com"),
                    &waddle_xmpp_core::xep0359::StanzaId::new(
                        "archive-1",
                        Jid::from(recipient.clone()),
                    ),
                )
                .await
                .expect("cancel");
        }
        let claimed = store
            .claim_due_outbox_jobs(DrainScope::All, 16)
            .await
            .expect("claim")
            .into_iter()
            .next()
            .expect("claimed job");
        let inbox = crate::notification_outbox::support::inbox_with_unread(
            &recipient,
            &bare("bob@example.com"),
            1,
        )
        .await;
        let outcome = store
            .publish_claimed_job(
                &claimed,
                &push_service,
                &push_store,
                &inbox,
                &blocking,
                &bare("push.example.com"),
            )
            .await
            .expect("publish");
        assert_eq!(
            matches!(
                outcome,
                NotificationOutboxPublishOutcome::Suppressed {
                    message_retracted: true,
                    ..
                }
            ),
            !live_sibling,
            "live sibling {live_sibling}, pending cancellation {cancellation_pending}: got {outcome:?}"
        );
    }
}

// The push names its message's position in the conversation archive as
// `<context seq/>` (the v1 envelope's `seq`): the recipient's own archive for
// a direct message. A message the archive does not hold goes out without it.
#[tokio::test]
async fn drained_job_context_carries_the_archive_position() {
    let store = store().await;
    store
        .execute(
            "INSERT INTO mam_messages (id, room_jid, timestamp, from_jid, to_jid, archive_seq) \
             VALUES ('archive-41', 'alice@example.com', '2026-01-01T00:00:00Z', \
                     'bob@example.com/phone', 'alice@example.com', 41)",
            (),
        )
        .await
        .expect("archived message");
    enqueue_jobs_for_test(&store, &candidate("archive-41"), &[target()]).await;
    let mut rows = store
        .query("SELECT context_xml FROM notification_outbox", ())
        .await
        .expect("rows");
    let context: minidom::Element = rows
        .next()
        .await
        .expect("row")
        .expect("job")
        .get::<String>(0)
        .expect("context")
        .parse()
        .expect("context XML");
    assert_eq!(context.attr("seq"), Some("41"));
    assert_eq!(context.attr("stanza-id"), Some("archive-41"));
}

// A job that mixes a live and a retracted message, with the retracted text
// already frozen into its summary and approved payload: the retraction
// scrubs both, whether the job is still queued or already claimed, and the
// item then published is frozen anew without the text.
#[tokio::test]
async fn retraction_scrubs_an_approved_job_that_also_announces_a_live_message() {
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    for claimed_first in [false, true] {
        let store = store().await;
        let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
        enqueue_jobs_for_test(
            &store,
            &candidate("archive-1"),
            std::slice::from_ref(&target),
        )
        .await;
        enqueue_jobs_for_test(&store, &candidate("archive-2"), &[target]).await;
        let claim = || async {
            store
                .claim_due_outbox_jobs(DrainScope::All, 16)
                .await
                .expect("claim")
                .into_iter()
                .next()
                .expect("job")
        };
        let retract = || async {
            store
                .cancel_retracted_message(
                    &bare("bob@example.com"),
                    &waddle_xmpp_core::xep0359::StanzaId::new(
                        "archive-1",
                        Jid::from(recipient.clone()),
                    ),
                )
                .await
                .expect("cancel");
        };
        // An earlier attempt froze the text and was released before the push
        // service saw it.
        let frozen = String::from(
            &claim()
                .await
                .to_xep0357_pubsub_item()
                .payload
                .expect("notification payload"),
        )
        .replace(
            "</x>",
            "<field var='last-message-body'><value>retracted secret</value></field></x>",
        );
        assert!(frozen.contains("retracted secret"));
        assert_eq!(
            store
                .execute(
                    "UPDATE notification_outbox SET summary_body = 'retracted secret', \
                     approved_payload_xml = ?, status = 'queued', claim_token = NULL, \
                     claimed_at_ms = NULL, next_attempt_at_ms = NULL",
                    waddle_server::db_params![frozen],
                )
                .await
                .expect("freeze"),
            1,
            "both messages share one job"
        );
        let claimed = if claimed_first {
            // The worker holds the job, text included, when the retraction
            // lands.
            let stale = claim().await;
            assert!(String::from(
                &stale
                    .to_xep0357_pubsub_item()
                    .payload
                    .expect("stale payload")
            )
            .contains("retracted secret"));
            retract().await;
            stale
        } else {
            retract().await;
            claim().await
        };
        let inbox = crate::notification_outbox::support::inbox_with_unread(
            &recipient,
            &bare("bob@example.com"),
            1,
        )
        .await;
        let outcome = store
            .publish_claimed_job(
                &claimed,
                &push_service,
                &push_store,
                &inbox,
                &blocking,
                &bare("push.example.com"),
            )
            .await
            .expect("publish");
        assert!(
            matches!(outcome, NotificationOutboxPublishOutcome::Published { .. }),
            "claimed first {claimed_first}: the live message still notifies: {outcome:?}"
        );
        let mut rows = store
            .query(
                "SELECT summary_body, approved_payload_xml FROM notification_outbox",
                (),
            )
            .await
            .expect("rows");
        let row = rows.next().await.expect("row").expect("job row");
        assert!(row.get::<Option<String>>(0).expect("summary").is_none());
        let approved = row.get::<String>(1).expect("approved payload");
        assert!(
            !approved.contains("retracted secret"),
            "claimed first {claimed_first}: {approved}"
        );
    }
}

// #1126: a user who reconnects and reads the message inside the
// notification window must not get an OS push for it. At publish
// time the conversation's inbox entry exists with unread 0 →
// suppress, terminally.
#[tokio::test]
async fn unread_zero_job_is_suppressed_not_published() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(&store, &candidate("archive-1"), &[target]).await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    // Recipient read everything before the outbox drained: the entry
    // exists and its unread count was cleared to 0.
    let inbox = inbox_with_read_entry(
        &recipient,
        &bare("bob@example.com"),
        waddle_xmpp::inbox::ConversationKind::Direct,
    )
    .await;

    let outcome = store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("publish");

    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Suppressed { .. }),
        "#1126: unread-count 0 at publish time must suppress, got {outcome:?}"
    );
    assert!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .is_empty(),
        "a suppressed job must not enqueue a durable Push Service publish job"
    );
    assert!(
        store
            .pending_outbox_jobs()
            .await
            .expect("pending jobs")
            .is_empty(),
        "suppression is terminal — the job must not stay queued or retry"
    );
}

#[tokio::test]
async fn unread_zero_does_not_suppress_call_job() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(
        &store,
        &crate::notification_outbox::calls::call_candidate("call-archive", "session", false),
        &[target],
    )
    .await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    // A read DM inbox entry must not suppress the independent invitation.
    let inbox = inbox_with_read_entry(
        &recipient,
        &bare("bob@example.com"),
        waddle_xmpp::inbox::ConversationKind::Direct,
    )
    .await;

    let outcome = store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("publish");

    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Published { .. }),
        "a call must publish independently of the inbox unread count: {outcome:?}"
    );
    assert_eq!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .len(),
        1
    );
    assert!(
        store
            .pending_outbox_jobs()
            .await
            .expect("pending jobs")
            .is_empty(),
        "published call job must not remain pending"
    );
}

// #1126 safety valve: an ABSENT inbox entry is "no information", not
// "read". The inbox projection is written on a separate path whose
// failures are swallowed, so suppressing on absence would turn a
// transient projection failure into total notification loss. Absent
// entries keep the pre-#1126 behavior: publish (with count 0).
#[tokio::test]
async fn missing_inbox_entry_still_publishes() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(&store, &candidate("archive-1"), &[target]).await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    // No inbox entry at all for the conversation (projection lagged
    // or its write failed).
    let inbox = waddle_xmpp::inbox::storage::InMemoryInboxStorage::new();

    let outcome = store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("publish");

    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Published { .. }),
        "an absent inbox entry must NOT suppress the push, got {outcome:?}"
    );
    assert_eq!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .len(),
        1
    );
}

// #1126 groupchat coverage: mention classes resolve their unread via
// the MUC room's inbox entry — a read room entry (unread 0) must
// suppress just like the DM path.
#[tokio::test]
async fn read_channel_mention_job_is_suppressed() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let room = bare("room@conference.example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    let candidate = groupchat_candidate_for(
        &recipient,
        &room,
        "room@conference.example.com/bob".parse().expect("occupant"),
        "archive-mention-1",
        NotificationClass::PersonalMention,
    );
    enqueue_jobs_for_test(&store, &candidate, &[target]).await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    let inbox = inbox_with_read_entry(
        &recipient,
        &room,
        waddle_xmpp::inbox::ConversationKind::MucRoom,
    )
    .await;

    let outcome = store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("publish");

    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Suppressed { .. }),
        "#1126: a read MUC room entry must suppress a mention push, got {outcome:?}"
    );
    assert!(push_service
        .queued_publish_jobs()
        .await
        .expect("queued push jobs")
        .is_empty());
}

// #1126 companion: a genuinely offline recipient (unread >= 1) still
// gets the push — suppression only applies to already-read messages.
#[tokio::test]
async fn unread_nonzero_job_still_publishes() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(&store, &candidate("archive-1"), &[target]).await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 2).await;

    let outcome = store
        .publish_claimed_job(
            &claimed,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("publish");

    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Published { .. }),
        "legitimate offline pushes must still fire, got {outcome:?}"
    );
    assert_eq!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .len(),
        1,
        "an unread conversation must enqueue the durable Push Service publish job"
    );
}

#[tokio::test]
async fn new_candidate_after_claim_creates_fresh_queued_job() {
    let store = store().await;
    let target = target();
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-1"),
        std::slice::from_ref(&target),
    )
    .await;

    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].message_count(), 1);
    enqueue_jobs_for_test(&store, &candidate("archive-2"), &[target]).await;

    let jobs = store.pending_outbox_jobs().await.expect("jobs");
    assert_eq!(jobs.len(), 2);
    assert!(jobs
        .iter()
        .any(|job| job.status() == NotificationOutboxStatus::InProgress));
    let queued = jobs
        .iter()
        .find(|job| job.status() == NotificationOutboxStatus::Queued)
        .expect("fresh queued job");
    assert_eq!(queued.message_count(), 1);
    assert_ne!(queued.job_id(), claimed[0].job_id());
}

#[tokio::test]
async fn coalesce_retry_creates_fresh_job_when_queued_job_is_claimed_after_select() {
    let store = store().await;
    let target = target();
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-race-1"),
        std::slice::from_ref(&target),
    )
    .await;
    store
        .db
        .guard()
        .await
        .expect("db guard")
        .execute(
            r#"
            CREATE TRIGGER simulate_notification_outbox_claim_race
            BEFORE UPDATE OF message_count ON notification_outbox
            WHEN OLD.status = 'queued'
            BEGIN
                UPDATE notification_outbox
                SET status = 'in-progress',
                    claimed_at_ms = OLD.updated_at_ms + 1,
                    claim_token = 'race-claim',
                    updated_at_ms = OLD.updated_at_ms + 1
                WHERE job_id = OLD.job_id;
                SELECT RAISE(IGNORE);
            END;
            "#,
            (),
        )
        .await
        .expect("install coalesce race trigger");

    enqueue_jobs_for_test(&store, &candidate("archive-race-2"), &[target]).await;

    let jobs = store.pending_outbox_jobs().await.expect("jobs");
    assert_eq!(jobs.len(), 2);
    assert!(jobs
        .iter()
        .any(|job| job.status() == NotificationOutboxStatus::InProgress
            && job.message_count() == 1
            && job.claim_token() == Some("race-claim")));
    let queued = jobs
        .iter()
        .find(|job| job.status() == NotificationOutboxStatus::Queued)
        .expect("fresh queued job from retry");
    assert_eq!(queued.message_count(), 1);
    assert_eq!(
        queued.sender_jids(),
        &["bob@example.com/test-resource"
            .parse::<Jid>()
            .expect("sender resource")]
    );
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim replacement job");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].status(), NotificationOutboxStatus::InProgress);
    assert_eq!(claimed[0].message_count(), 1);
    assert_ne!(claimed[0].claim_token(), Some("race-claim"));
    assert!(store
        .pending_candidates(16)
        .await
        .expect("pending candidates")
        .is_empty());
}

#[tokio::test]
async fn coalescing_new_candidate_clears_retry_backoff() {
    let store = store().await;
    let target = target();
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-1"),
        std::slice::from_ref(&target),
    )
    .await;
    let claimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim")
        .into_iter()
        .next()
        .expect("claimed job");
    assert_eq!(
        store
            .schedule_retry_or_fail(&claimed, "temporary failure".to_string())
            .await
            .expect("schedule retry"),
        Some(1)
    );
    assert!(
        store
            .claim_due_outbox_jobs(DrainScope::All, 16)
            .await
            .expect("backoff claim")
            .is_empty(),
        "retry backoff should hide the job until new work arrives"
    );

    enqueue_jobs_for_test(&store, &candidate("archive-2"), &[target]).await;

    let reclaimed = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim after coalesce");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].message_count(), 2);
    assert_eq!(reclaimed[0].attempt_count(), 1);
}

#[tokio::test]
async fn publish_rejects_non_first_party_outbox_target() {
    let telemetry = waddle_xmpp::telemetry::test_support::acquire().await;
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("archive-1"), &[foreign_target()]).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let push_service = waddle_server::push_service::DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-service").await.unwrap(),
        b"waddle-push-service-test-secret-key",
    )
    .await
    .expect("push service");
    let push_store = waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
        Database::in_memory("push-regs").await.unwrap(),
    )
    .await
    .expect("push registrations");
    let inbox = inbox_with_unread(&bare("alice@example.com"), &bare("bob@example.com"), 1).await;

    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 16,
            },
        )
        .await
        .expect("drain outbox");

    assert_eq!(outcomes.len(), 1);
    assert!(matches!(
        outcomes[0],
        NotificationOutboxPublishOutcome::Failed { .. }
    ));
    assert_eq!(
        telemetry.counter_sum("xmpp.push.disposition", &[("disposition", "dead_letter")]),
        Some(1)
    );
    assert_eq!(
        telemetry.counter_sum("xmpp.push.outbox_dead_lettered", &[]),
        Some(1)
    );

    assert!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queued push jobs")
            .is_empty(),
        "foreign outbox target must not enqueue a first-party Push Service job"
    );
}

#[tokio::test]
async fn push_registration_lookup_error_retries_each_claimed_outbox_job() {
    let telemetry = waddle_xmpp::telemetry::test_support::acquire().await;
    let store = store().await;
    enqueue_jobs_for_test(
        &store,
        &candidate("archive-1"),
        &[target_named("web-node-1"), target_named("web-node-2")],
    )
    .await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let push_service = waddle_server::push_service::DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-service").await.unwrap(),
        b"waddle-push-service-test-secret-key",
    )
    .await
    .expect("push service");
    let inbox = inbox_with_unread(&bare("alice@example.com"), &bare("bob@example.com"), 1).await;

    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &FailingPushStore,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 16,
            },
        )
        .await
        .expect("drain");

    assert_eq!(
        telemetry.counter_sum(
            "xmpp.push.outbox_retry_scheduled",
            &[("reason", "registration_lookup")],
        ),
        Some(2),
    );
    assert_eq!(
        telemetry
            .counter_sum("xmpp.push.outbox_retry_scheduled", &[("reason", "unknown")])
            .unwrap_or(0),
        0,
    );
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|outcome| matches!(
        outcome,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    )));
    let pending = store.pending_outbox_jobs().await.expect("pending");
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|job| {
        job.status() == NotificationOutboxStatus::Queued && job.attempt_count() == 1
    }));
}

#[tokio::test]
async fn prune_completed_removes_only_finished_jobs_and_outboxed_candidates() {
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("archive-old"), &[target()]).await;
    let old_job = store
        .claim_due_outbox_jobs(DrainScope::All, 16)
        .await
        .expect("claim old job")
        .into_iter()
        .next()
        .expect("old job");
    assert!(store.mark_job_published(&old_job).await.expect("published"));

    enqueue_jobs_for_test(&store, &candidate("archive-live"), &[target()]).await;
    let cutoff_ms = waddle_server::time::now_ms().saturating_sub(1_000);
    let old_ms = cutoff_ms.saturating_sub(1);
    store
        .execute(
            "UPDATE notification_candidates SET outboxed_at_ms = ? WHERE stanza_id = ?",
            waddle_server::db_params![old_ms, "archive-old"],
        )
        .await
        .expect("age old candidate");
    store
        .execute(
            "UPDATE notification_outbox SET updated_at_ms = ? WHERE job_id = ?",
            waddle_server::db_params![old_ms, old_job.job_id().as_str()],
        )
        .await
        .expect("age old job");

    store
        .execute(
            "UPDATE notification_outbox_lineage SET settled_at_ms = ? WHERE job_id = ?",
            waddle_server::db_params![
                waddle_server::time::now_ms().saturating_sub(9 * 24 * 60 * 60 * 1_000),
                old_job.job_id().as_str()
            ],
        )
        .await
        .expect("provider scheduling disposition aged beyond the tail");
    let pruned = store
        .prune_completed_before(cutoff_ms, 100)
        .await
        .expect("prune");

    assert_eq!(pruned.candidates_deleted, 1);
    assert_eq!(pruned.jobs_deleted, 1);
    let mut candidate_count = store
        .query("SELECT COUNT(*) FROM notification_candidates", ())
        .await
        .expect("candidate count query");
    let candidate_row = candidate_count
        .next()
        .await
        .expect("candidate count row")
        .expect("candidate count");
    assert_eq!(candidate_row.get::<i64>(0).expect("candidate count"), 1);
    let pending_jobs = store.pending_outbox_jobs().await.expect("pending jobs");
    assert_eq!(pending_jobs.len(), 1);
    assert_eq!(pending_jobs[0].status(), NotificationOutboxStatus::Queued);
}

#[tokio::test]
async fn prune_completed_deletes_outboxed_candidates_in_ordered_batches() {
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("archive-oldest"), &[target()]).await;
    enqueue_jobs_for_test(&store, &candidate("archive-older"), &[target()]).await;
    enqueue_jobs_for_test(&store, &candidate("archive-live"), &[target()]).await;
    let cutoff_ms = waddle_server::time::now_ms().saturating_sub(1_000);
    let oldest_ms = cutoff_ms.saturating_sub(2);
    let older_ms = cutoff_ms.saturating_sub(1);
    let live_ms = cutoff_ms.saturating_add(1);
    store
        .execute(
            "UPDATE notification_candidates SET outboxed_at_ms = ? WHERE stanza_id = ?",
            waddle_server::db_params![oldest_ms, "archive-oldest"],
        )
        .await
        .expect("age oldest candidate");
    store
        .execute(
            "UPDATE notification_candidates SET outboxed_at_ms = ? WHERE stanza_id = ?",
            waddle_server::db_params![older_ms, "archive-older"],
        )
        .await
        .expect("age older candidate");
    store
        .execute(
            "UPDATE notification_candidates SET outboxed_at_ms = ? WHERE stanza_id = ?",
            waddle_server::db_params![live_ms, "archive-live"],
        )
        .await
        .expect("keep live candidate");

    store
        .execute(
            "UPDATE notification_outbox_lineage SET settled_at_ms = ?",
            waddle_server::db_params![
                waddle_server::time::now_ms().saturating_sub(9 * 24 * 60 * 60 * 1_000)
            ],
        )
        .await
        .expect("terminal scheduling dispositions");
    let pruned = store
        .prune_completed_before(cutoff_ms, 1)
        .await
        .expect("prune");

    assert_eq!(pruned.candidates_deleted, 1);
    assert_eq!(pruned.jobs_deleted, 0);
    let mut rows = store
        .query(
            "SELECT stanza_id FROM notification_candidates ORDER BY outboxed_at_ms ASC",
            (),
        )
        .await
        .expect("candidate query");
    let mut remaining = Vec::new();
    while let Some(row) = rows.next().await.expect("candidate row") {
        remaining.push(row.get::<String>(0).expect("stanza id"));
    }
    assert_eq!(
        remaining,
        vec!["archive-older".to_string(), "archive-live".to_string()]
    );
}

#[tokio::test]
async fn prune_completed_reaps_policy_retry_dead_lettered_candidate() {
    let store = store().await;
    let candidate = candidate("archive-policy-retries-exhausted");
    store
        .insert_candidate(&candidate)
        .await
        .expect("insert candidate");
    let cutoff_ms = waddle_server::time::now_ms().saturating_sub(1_000);
    let old_ms = cutoff_ms.saturating_sub(1);
    store
        .execute(
            r#"
            UPDATE notification_candidates
            SET outboxed_at_ms = ?,
                suppressed_reason = ?
            WHERE stanza_id = ?
            "#,
            waddle_server::db_params![
                old_ms,
                "policy_retries_exhausted",
                "archive-policy-retries-exhausted",
            ],
        )
        .await
        .expect("mark candidate dead-lettered");

    let pruned = store
        .prune_completed_before(cutoff_ms, 100)
        .await
        .expect("prune");

    assert_eq!(pruned.candidates_deleted, 1);
    assert_eq!(pruned.jobs_deleted, 0);
    let mut rows = store
        .query(
            "SELECT COUNT(*) FROM notification_candidates WHERE stanza_id = ?",
            waddle_server::db_params!["archive-policy-retries-exhausted"],
        )
        .await
        .expect("candidate count query");
    let row = rows
        .next()
        .await
        .expect("candidate count row")
        .expect("candidate count");
    assert_eq!(row.get::<i64>(0).expect("candidate count"), 0);
}

#[tokio::test]
async fn repeated_expired_outbox_claims_park_uncertain_work_at_the_budget() {
    let telemetry = waddle_xmpp::telemetry::test_support::acquire().await;
    let store = store().await;
    enqueue_jobs_for_test(&store, &candidate("expired-budget"), &[target()]).await;
    let mut job = store
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("initial claim")
        .remove(0);
    let payload = job.to_xep0357_pubsub_item().payload.expect("payload");
    store
        .execute(
            "UPDATE notification_outbox SET queue_acceptance_may_exist = 1, approved_payload_xml = ? WHERE job_id = ?",
            waddle_server::db_params![String::from(&payload), job.job_id().as_str()],
        )
        .await
        .expect("unknown queue acceptance");
    for (index, (minimum_delay_ms, maximum_delay_ms)) in [
        (225_000, 375_000),
        (450_000, 750_000),
        (900_000, 1_500_000),
        (1_800_000, 3_000_000),
    ]
    .into_iter()
    .enumerate()
    {
        expire_claim_into_backoff(&store, &job, minimum_delay_ms, maximum_delay_ms).await;
        store
            .execute(
                "UPDATE notification_outbox SET next_attempt_at_ms = 1 WHERE job_id = ?",
                waddle_server::db_params![job.job_id().as_str()],
            )
            .await
            .expect("advance retry deadline");
        let mut claimed = store
            .claim_due_outbox_jobs(DrainScope::All, 1)
            .await
            .expect("recover claim");
        assert_eq!(claimed.len(), 1);
        assert_ne!(claimed[0].claim_token(), job.claim_token());
        job = claimed.remove(0);
        assert_eq!(job.attempt_count(), index as i64 + 1);
    }
    store
        .execute(
            "UPDATE notification_outbox SET claimed_at_ms = 1 WHERE job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("expire final claim");
    assert!(store
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("exhausted recovery")
        .is_empty());
    for _ in 0..3 {
        assert!(store
            .claim_due_outbox_jobs(DrainScope::All, 1)
            .await
            .expect("parked recovery")
            .is_empty());
    }
    assert_eq!(failed_outbox_jobs_count(&store).await, 1);
    let mut rows = store
        .query(
            "SELECT attempt_count, next_attempt_at_ms, claim_token, queue_acceptance_may_exist, approved_payload_xml, (SELECT COUNT(*) FROM notification_outbox_lineage WHERE job_id = notification_outbox.job_id AND settled_at_ms IS NULL) FROM notification_outbox WHERE job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("parked custody");
    let row = rows.next().await.expect("row").expect("parked job");
    assert_eq!(row.get::<i64>(0).expect("attempts"), 5);
    assert!(row.get::<Option<i64>>(1).expect("deadline").is_none());
    assert!(row.get::<Option<String>>(2).expect("token").is_none());
    assert_eq!(row.get::<i64>(3).expect("uncertainty"), 1);
    assert_eq!(
        row.get::<String>(4).expect("approved payload"),
        String::from(&payload)
    );
    assert_eq!(row.get::<i64>(5).expect("unsettled lineage"), 1);
    drop(rows);
    assert_eq!(
        store
            .prune_completed_before(i64::MAX, 16)
            .await
            .expect("prune")
            .jobs_deleted,
        0
    );
    assert_eq!(
        telemetry.counter_sum("xmpp.push.disposition", &[("disposition", "parked")]),
        Some(1)
    );
    assert_eq!(
        telemetry
            .counter_sum("xmpp.push.outbox_dead_lettered", &[])
            .unwrap_or(0),
        0
    );
}

#[tokio::test]
async fn persistent_outbox_policy_failures_stop_at_the_budget() {
    let telemetry = waddle_xmpp::telemetry::test_support::acquire().await;
    let store = store().await;
    let recipient = bare("alice@example.com");
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(&store, &candidate("policy-budget"), &[target]).await;
    let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 1).await;
    for attempt in 1..=5 {
        let outcome = store
            .drain_due_outbox_jobs(
                &push_service,
                &push_store,
                &inbox,
                &FailingBlockingStorage,
                &bare("push.example.com"),
                DrainBatch {
                    scope: DrainScope::All,
                    batch_size: 1,
                },
            )
            .await
            .expect("policy failure");
        assert_eq!(outcome.len(), 1);
        assert_eq!(
            matches!(outcome[0], NotificationOutboxPublishOutcome::Failed { .. }),
            attempt == 5
        );
        store
            .execute(
                "UPDATE notification_outbox SET next_attempt_at_ms = 1 WHERE status = 'queued'",
                (),
            )
            .await
            .expect("advance retry");
    }
    assert!(store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &FailingBlockingStorage,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1
            },
        )
        .await
        .expect("exhausted policy")
        .is_empty());
    assert!(push_service
        .queued_publish_jobs()
        .await
        .expect("provider queue")
        .is_empty());
    assert_eq!(
        telemetry.counter_sum(
            "xmpp.push.outbox_retry_scheduled",
            &[("reason", "policy_lookup")]
        ),
        Some(4)
    );
    assert_eq!(
        telemetry.counter_sum("xmpp.push.disposition", &[("disposition", "dead_letter")]),
        Some(1)
    );
}

#[tokio::test]
async fn parked_outbox_reconciles_revocation_from_a_separate_push_database() {
    let telemetry = waddle_xmpp::telemetry::test_support::acquire().await;
    let store = store().await;
    let recipient = bare("alice@example.com");
    let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(
        &store,
        &candidate("parked-revocation"),
        std::slice::from_ref(&target),
    )
    .await;
    let job = store
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("claim")
        .remove(0);
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 1).await;
    store
        .publish_claimed_job(
            &job,
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("queue acceptance");
    // The queue commit succeeded but its reply never closed the outbox owner.
    // Repeated uncertain retries have now exhausted that owner's budget.
    store.execute("UPDATE notification_outbox SET status = 'failed', attempt_count = 5, queue_acceptance_may_exist = 1, published_at_ms = NULL WHERE job_id = ?", waddle_server::db_params![job.job_id().as_str()]).await.expect("park exhausted owner");
    let db = push_service.database();
    db.guard()
        .await
        .expect("provider db")
        .execute(
            "UPDATE push_publish_jobs SET upstream_completed = 0 WHERE ancestry_job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("lost completion acknowledgment");
    assert!(store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1
            },
        )
        .await
        .expect("parked drain")
        .is_empty());
    assert_eq!(
        push_service
            .queued_publish_jobs()
            .await
            .expect("queue")
            .len(),
        1
    );
    push_service
        .remove_registered_nodes_for_owner(
            &recipient,
            "push.example.com",
            Some(target.node().as_str()),
        )
        .await
        .expect("authoritative revocation");
    // Endpoint revocation and upstream outbox reconciliation are distinct
    // lifecycle transitions. Measure this owner's reconciliation separately.
    let revoked_before_reconciliation = telemetry
        .counter_sum(
            "xmpp.push.disposition",
            &[("disposition", "registration_revoked")],
        )
        .unwrap_or(0);
    let outcomes = store
        .drain_due_outbox_jobs(
            &push_service,
            &push_store,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1,
            },
        )
        .await
        .expect("terminal-only reconciliation");
    assert!(matches!(
        outcomes.as_slice(),
        [NotificationOutboxPublishOutcome::Failed { .. }]
    ));
    let mut rows = store
        .query(
            "SELECT queue_acceptance_may_exist FROM notification_outbox WHERE job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("outbox disposition");
    assert_eq!(
        rows.next()
            .await
            .expect("row")
            .expect("retained outbox")
            .get::<i64>(0)
            .expect("certainty"),
        0
    );
    let mut rows = db
        .guard()
        .await
        .expect("db")
        .query(
            "SELECT upstream_completed FROM push_publish_jobs WHERE ancestry_job_id = ?",
            waddle_server::db_params![job.job_id().as_str()],
        )
        .await
        .expect("ack");
    assert_eq!(
        rows.next()
            .await
            .expect("row")
            .expect("retained provider proof")
            .get::<i64>(0)
            .expect("completed"),
        1
    );
    assert_eq!(
        telemetry
            .counter_sum(
                "xmpp.push.disposition",
                &[("disposition", "registration_revoked")]
            )
            .expect("reconciliation disposition")
            - revoked_before_reconciliation,
        1,
        "reconciling this outbox owner records one additional transition",
    );
}

#[tokio::test]
async fn bounded_parked_probes_rotate_past_unresolved_owners_across_restarts() {
    let store = store().await;
    let recipient = bare("alice@example.com");
    let (push, registrations, target) = first_party_push_setup(&recipient).await;
    enqueue_jobs_for_test(
        &store,
        &candidate("later-terminal-proof"),
        std::slice::from_ref(&target),
    )
    .await;
    let terminal = store
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("claim")
        .remove(0);
    let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 1).await;
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    store
        .publish_claimed_job(
            &terminal,
            &push,
            &registrations,
            &inbox,
            &blocking,
            &bare("push.example.com"),
        )
        .await
        .expect("acceptance");
    store.execute("UPDATE notification_outbox SET status = 'failed', queue_acceptance_may_exist = 1, attempt_count = 5, next_attempt_at_ms = 2, published_at_ms = NULL WHERE job_id = ?", waddle_server::db_params![terminal.job_id().as_str()]).await.expect("park terminal owner");
    // These older frozen owners crossed the uncertainty boundary before a
    // crash, so no provider acceptance or authoritative terminal proof exists.
    for _ in 0..2 {
        store.execute(
            "INSERT INTO notification_outbox (job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, status, attempt_count, policy_error_count, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist, next_attempt_at_ms, created_at_ms, updated_at_ms) SELECT ?, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, 'failed', 5, 0, approved_payload_xml, approved_publish_options_xml, 1, 1, created_at_ms, updated_at_ms FROM notification_outbox WHERE job_id = ?",
            waddle_server::db_params![uuid::Uuid::new_v4().to_string(), terminal.job_id().as_str()],
        ).await.expect("unknown parked owner");
    }
    push.remove_registered_nodes_for_owner(
        &recipient,
        "push.example.com",
        Some(target.node().as_str()),
    )
    .await
    .expect("terminal proof");
    for _ in 0..2 {
        assert!(
            store
                .drain_due_outbox_jobs(
                    &push,
                    &registrations,
                    &inbox,
                    &blocking,
                    &bare("push.example.com"),
                    DrainBatch {
                        scope: DrainScope::All,
                        batch_size: 1
                    },
                )
                .await
                .expect("bounded unresolved probe")
                .is_empty(),
            "one unresolved owner per pass keeps later proof outside this batch"
        );
    }
    // Reconstruct the store to prove fairness survives worker/store restart.
    let resumed = NotificationOutboxStore::try_new(store.db.clone())
        .await
        .expect("restart store");
    let completed = resumed
        .drain_due_outbox_jobs(
            &push,
            &registrations,
            &inbox,
            &blocking,
            &bare("push.example.com"),
            DrainBatch {
                scope: DrainScope::All,
                batch_size: 1,
            },
        )
        .await
        .expect("later terminal probe");
    assert!(
        matches!(completed.as_slice(), [NotificationOutboxPublishOutcome::Failed { job_id }] if job_id == terminal.job_id())
    );
    let mut rows = store.query("SELECT COUNT(*) FROM notification_outbox WHERE status = 'failed' AND queue_acceptance_may_exist = 1", ()).await.expect("remaining custody");
    assert_eq!(
        rows.next()
            .await
            .expect("row")
            .expect("count")
            .get::<i64>(0)
            .expect("count"),
        2
    );
}

#[tokio::test]
async fn missed_call_publishes_with_real_unread_count_including_zero() {
    for unread in [0, 3] {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
        let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
        enqueue_jobs_for_test(
            &store,
            &crate::notification_outbox::calls::missed_call_candidate("retract-archive", "session"),
            &[target],
        )
        .await;
        let claimed = store
            .claim_due_outbox_jobs(DrainScope::All, 16)
            .await
            .expect("claim")
            .remove(0);
        let inbox = if unread == 0 {
            inbox_with_read_entry(
                &recipient,
                &bare("bob@example.com"),
                waddle_xmpp::inbox::ConversationKind::Direct,
            )
            .await
        } else {
            inbox_with_unread(&recipient, &bare("bob@example.com"), unread).await
        };
        let outcome = store
            .publish_claimed_job(
                &claimed,
                &push_service,
                &push_store,
                &inbox,
                &blocking,
                &bare("push.example.com"),
            )
            .await
            .expect("publish");
        assert!(matches!(
            outcome,
            NotificationOutboxPublishOutcome::Published { .. }
        ));
        let jobs = push_service
            .queued_publish_jobs()
            .await
            .expect("queued publish");
        assert_eq!(jobs.len(), 1);
        let db = push_service.database();
        let conn = db.guard().await.expect("database");
        let mut rows = conn
            .query(
                "SELECT payload_xml FROM push_publish_jobs WHERE item_id = ?",
                waddle_server::db_params![jobs[0].item_id()],
            )
            .await
            .expect("approved payload");
        let payload: minidom::Element = rows
            .next()
            .await
            .expect("read row")
            .expect("job")
            .get::<String>(0)
            .expect("XML")
            .parse()
            .expect("payload");
        let summary = payload
            .get_child("x", waddle_xmpp::xep::NS_DATA_FORMS)
            .expect("summary");
        let count = summary
            .children()
            .find(|field| field.attr("var") == Some("message-count"))
            .expect("count")
            .get_child("value", waddle_xmpp::xep::NS_DATA_FORMS)
            .expect("value")
            .text();
        assert_eq!(count, unread.to_string());
        assert!(payload
            .get_child("context", WADDLE_PUSH_CONTEXT_NS)
            .expect("context")
            .get_child("call", WADDLE_PUSH_CONTEXT_NS)
            .is_none());
    }
}

#[tokio::test]
async fn missed_call_blocked_after_drain_does_not_publish() {
    for blocked_jid in ["bob@example.com", "bob@example.com/laptop", "example.com"] {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let (push_service, push_store, target) = first_party_push_setup(&recipient).await;
        enqueue_jobs_for_test(
            &store,
            &crate::notification_outbox::calls::missed_call_candidate("blocked-retract", "session"),
            &[target],
        )
        .await;
        let claimed = store
            .claim_due_outbox_jobs(DrainScope::All, 16)
            .await
            .expect("claim")
            .remove(0);
        // The block arrives after candidate admission and the T1 drain.
        let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
        blocking.set_blocklist_jids(
            recipient.clone(),
            vec![blocked_jid.parse().expect("blocked JID")],
        );
        let inbox = inbox_with_unread(&recipient, &bare("bob@example.com"), 3).await;
        let outcome = store
            .publish_claimed_job(
                &claimed,
                &push_service,
                &push_store,
                &inbox,
                &blocking,
                &bare("push.example.com"),
            )
            .await
            .expect("publish gate");
        assert!(
            matches!(outcome, NotificationOutboxPublishOutcome::Failed { .. }),
            "{blocked_jid}: {outcome:?}"
        );
        assert!(push_service
            .queued_publish_jobs()
            .await
            .expect("publish jobs")
            .is_empty());
        assert!(store
            .pending_outbox_jobs()
            .await
            .expect("pending outbox")
            .is_empty());
    }
}
