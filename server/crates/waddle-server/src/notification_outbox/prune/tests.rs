use super::{NotificationOutboxError, NotificationOutboxPruneOutcome, NotificationOutboxStore};
use crate::db::Database;
use crate::ingress::test_support::IngressFixture;
use crate::ingress_substrate::EnteredTransaction;
use crate::ingress_substrate::{
    gc_expired_aliases, AliasGcBudget, MessageEnvelope, ALIAS_RETENTION,
};
use crate::ingress_uow::{
    CanonicalMessageRepository, EffectDescendantRepository, EffectIntentRepository,
    EffectReceiptRepository, SmIngressRepository, SmIngressStreamRepository,
};
use crate::notification_outbox::test_support::{candidate, enqueue_jobs_for_test, target};
use crate::notification_outbox::NotificationCandidate;
use waddle_xmpp::ingress::{
    IngressEffectIntent, IngressOrdinal, MessageKey, NotificationActivityMutation,
    NotificationCandidateOutcome, SemanticDigest, WireHandledCount,
};
use waddle_xmpp::pending_delivery::SmSessionId;

async fn parent(
    fixture: &IngressFixture,
    candidate: &NotificationCandidate,
) -> (MessageKey, IngressEffectIntent) {
    let key = MessageKey::new();
    let intent = IngressEffectIntent::NotificationActivityPreview {
        owner: candidate.recipient_bare_jid.clone(),
        mutation: NotificationActivityMutation::NotificationCandidate {
            conversation: candidate.conversation_jid.clone(),
            archive_stanza_id: candidate.archive_stanza_id.clone(),
            outcome: NotificationCandidateOutcome::Inserted,
        },
    };
    let mut message =
        xmpp_parsers::message::Message::new(Some(candidate.recipient_bare_jid.clone().into()));
    message.from = Some(candidate.sender_jid.clone());
    message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        "original approved message".to_string(),
    );
    let mut tx = fixture.uow.begin().await.expect("canonical parent");
    CanonicalMessageRepository::record_message(
        &mut tx,
        key,
        &SemanticDigest::from_storage(1, [91; 32]).expect("digest"),
        Some(&MessageEnvelope::new(message)),
    )
    .await
    .expect("message");
    EffectIntentRepository::reconcile(&mut tx, key, std::slice::from_ref(&intent), false)
        .await
        .expect("intent");
    let receipt = crate::ingress::receipt_key(&intent).expect("receipt");
    EffectReceiptRepository::record_receipt(
        &mut tx,
        key,
        receipt.kind,
        &receipt.semantic_identity_hash,
    )
    .await
    .expect("operational receipt");
    CanonicalMessageRepository::terminalize(
        &mut tx,
        key,
        chrono::Utc::now() - chrono::Duration::days(20),
    )
    .await
    .expect("old terminal proof");
    tx.commit().await.expect("parent commit");
    (key, intent)
}

async fn backend_pid(tx: &mut crate::db::Transaction<'_>) -> i32 {
    let mut rows = tx
        .query("SELECT pg_backend_pid()", ())
        .await
        .expect("backend PID");
    rows.next()
        .await
        .expect("PID row")
        .expect("PID")
        .get(0)
        .expect("decode PID")
}

async fn blocked_pid(fixture: &IngressFixture, blocker: i32) -> Option<i32> {
    let conn = fixture.db.guard().await.expect("observe locks");
    let mut rows = conn.query("SELECT pid FROM pg_stat_activity WHERE ? = ANY(pg_blocking_pids(pid)) AND wait_event_type = 'Lock'", crate::db_params![blocker]).await.expect("blocked backend");
    rows.next()
        .await
        .expect("blocked row")
        .map(|row| row.get(0).expect("blocked PID"))
}

async fn await_prune_skip_or_lock(
    fixture: &IngressFixture,
    pruning: &tokio::task::JoinHandle<
        Result<NotificationOutboxPruneOutcome, NotificationOutboxError>,
    >,
    blocker: i32,
) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if pruning.is_finished() || blocked_pid(fixture, blocker).await.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("prune must promptly skip or reach the held row");
}

async fn collect_at(fixture: &IngressFixture, now: chrono::DateTime<chrono::Utc>) -> usize {
    gc_expired_aliases(
        &fixture.db,
        now,
        AliasGcBudget {
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            lock_timeout: std::time::Duration::from_secs(1),
            statement_timeout: std::time::Duration::from_secs(2),
            scan_timeout: std::time::Duration::from_secs(2),
            progress: Default::default(),
        },
    )
    .await
    .expect("canonical GC")
    .deleted_messages
}

async fn eligibility(fixture: &IngressFixture, key: MessageKey) -> chrono::DateTime<chrono::Utc> {
    let sql = { "SELECT retention_eligible_at FROM ingress_messages WHERE message_key = ?" };
    let conn = fixture.db.guard().await.expect("eligibility read");
    let mut rows = conn
        .query(sql, crate::db_params![key.to_storage().to_string()])
        .await
        .expect("eligibility row");
    let raw: String = rows
        .next()
        .await
        .expect("row")
        .expect("canonical row")
        .get(0)
        .expect("retention clock");
    chrono::DateTime::parse_from_rfc3339(&raw)
        .expect("retention timestamp")
        .with_timezone(&chrono::Utc)
}

async fn candidate_prune_waits_for_frontier_and_full_settlement_tail(fixture: IngressFixture) {
    let store = NotificationOutboxStore::try_new(fixture.db.clone())
        .await
        .expect("outbox");
    let candidate = candidate("prune-frontier-tail");
    store.insert_candidate(&candidate).await.expect("candidate");
    let (key, intent) = parent(&fixture, &candidate).await;
    let mut tx = EnteredTransaction::from_fixture_transaction(
        fixture.db.begin().await.expect("candidate custody"),
    );
    NotificationOutboxStore::attach_candidate_lineage_in_transaction(
        &mut tx,
        key,
        &intent.semantic_key(),
        &candidate,
    )
    .await
    .expect("attach custody");
    let id = NotificationOutboxStore::candidate_delivery_id_in_transaction(&mut tx, &candidate)
        .await
        .expect("delivery identity")
        .expect("candidate");
    tx.commit().await.expect("custody commit");
    store
        .execute("UPDATE notification_candidates SET outboxed_at_ms = 1", ())
        .await
        .expect("old outboxed candidate");
    let mut tx = fixture.uow.begin().await.expect("live stream ref");
    let stream = SmIngressStreamRepository::mint(&mut tx, &SmSessionId::new("prune-stream"))
        .await
        .expect("stream");
    SmIngressRepository::insert_sm_ref(
        &mut tx,
        stream,
        IngressOrdinal::FIRST,
        WireHandledCount::from_storage(1),
        key,
    )
    .await
    .expect("pending frontier ref");
    let settled = chrono::Utc::now();
    EffectDescendantRepository::settle_all(&mut tx, id, settled)
        .await
        .expect("settle candidate");
    tx.commit().await.expect("settlement commit");
    assert_eq!(
        collect_at(&fixture, settled + ALIAS_RETENTION).await,
        0,
        "a live frontier still protects canonical custody"
    );
    assert_eq!(
        store
            .prune_completed_before(crate::time::now_ms(), 16)
            .await
            .expect("frontier-protected prune")
            .candidates_deleted,
        0
    );
    let mut tx = fixture.uow.begin().await.expect("retire stream ref");
    SmIngressRepository::delete_stream_ref(&mut tx, stream, IngressOrdinal::FIRST)
        .await
        .expect("retire frontier ref");
    tx.commit().await.expect("frontier retirement commit");
    // The final frontier retirement starts its own complete eight-day tail.
    let retired = eligibility(&fixture, key).await;
    assert_eq!(collect_at(&fixture, retired).await, 0);
    assert_eq!(
        collect_at(
            &fixture,
            retired + ALIAS_RETENTION - chrono::Duration::microseconds(1)
        )
        .await,
        0
    );
    assert_eq!(
        store
            .prune_completed_before(crate::time::now_ms(), 16)
            .await
            .expect("full-tail prune")
            .candidates_deleted,
        0
    );
    assert_eq!(collect_at(&fixture, retired + ALIAS_RETENTION).await, 1);
    assert_eq!(
        store
            .prune_completed_before(crate::time::now_ms(), 16)
            .await
            .expect("expired prune")
            .candidates_deleted,
        1
    );
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_candidate_prune_waits_for_frontier_and_full_settlement_tail() {
    candidate_prune_waits_for_frontier_and_full_settlement_tail(IngressFixture::sqlite().await)
        .await;
}

#[tokio::test]
async fn standalone_candidate_prune_preserves_null_identity_and_ordered_batch_contract() {
    let store = crate::notification_outbox::test_support::store().await;
    assert!(!store
        .has_canonical_descendants(super::PruneMode::ordinary())
        .await
        .expect("standalone schema"));
    for id in ["first-null", "second", "quarantined", "pending"] {
        store
            .insert_candidate(&candidate(id))
            .await
            .expect("candidate");
    }
    store.execute("UPDATE notification_candidates SET delivery_id = NULL, outboxed_at_ms = 1 WHERE stanza_id = 'first-null'", ()).await.expect("legacy NULL identity");
    store
        .execute(
            "UPDATE notification_candidates SET outboxed_at_ms = 2 WHERE stanza_id = 'second'",
            (),
        )
        .await
        .expect("later completed candidate");
    store.execute("UPDATE notification_candidates SET outboxed_at_ms = 0, quarantined_at_ms = 1 WHERE stanza_id = 'quarantined'", ()).await.expect("protected quarantine");
    let first = store
        .prune_completed_before(3, 1)
        .await
        .expect("first batch");
    assert_eq!(first.candidates_deleted, 1);
    assert_eq!(store.count_all_candidates().await.expect("count"), 3);
    let mut rows = store
        .query(
            "SELECT stanza_id FROM notification_candidates WHERE stanza_id = 'first-null'",
            (),
        )
        .await
        .expect("NULL identity lookup");
    assert!(
        rows.next().await.expect("row").is_none(),
        "the complete tuple supports legacy NULL identities in age order"
    );
    drop(rows);
    assert_eq!(
        store
            .prune_completed_before(3, 1)
            .await
            .expect("second batch")
            .candidates_deleted,
        1
    );
    assert_eq!(
        store.count_all_candidates().await.expect("retained count"),
        2,
        "pending and quarantined candidates are protected"
    );
}
