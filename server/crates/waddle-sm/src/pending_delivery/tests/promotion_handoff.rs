//! Portable promotion keeps its transfer receipt independently of pending delivery.

use super::{
    bare, full, transient_row, Arc, DatabasePendingDeliveryStorage, InsertOutcome,
    PendingDeliveryStorage, QuotaPolicy, SmSessionId, Utc,
};

async fn portable_promotion_retry_survives_restart_and_delivery(database_url: &str) {
    let storage = DatabasePendingDeliveryStorage::open(
        Some(database_url),
        QuotaPolicy::CountCap { max_rows: 1 },
    )
    .await
    .expect("open portable pending storage without SM tables");
    let recipient = bare("alice@example.com");
    assert_eq!(
        storage
            .insert_fenced_and_prune_unacked(
                transient_row("alice@example.com", "original promotion"),
                "interrupted-stream",
                7,
            )
            .await
            .expect("commit pending handoff"),
        InsertOutcome::Inserted
    );
    drop(storage);

    // The pending commit survived, but the independent SM database still
    // contains the replay row because the process stopped before pruning it.
    let restarted = DatabasePendingDeliveryStorage::open(
        Some(database_url),
        QuotaPolicy::CountCap { max_rows: 1 },
    )
    .await
    .expect("restart pending storage");
    assert_eq!(
        restarted
            .insert_fenced_and_prune_unacked(
                transient_row("alice@example.com", "retry after restart"),
                "interrupted-stream",
                7,
            )
            .await
            .expect("repeat committed promotion at quota"),
        InsertOutcome::Inserted
    );
    let rows = restarted
        .list(&recipient)
        .await
        .expect("list single handoff");
    assert_eq!(rows.len(), 1, "retry must not duplicate pending custody");
    assert_eq!(
        restarted
            .insert_fenced_and_prune_unacked(
                transient_row("alice@example.com", "independent next sequence"),
                "interrupted-stream",
                8,
            )
            .await
            .expect("new sequence respects quota"),
        InsertOutcome::QuotaExceeded
    );

    restarted
        .delete_row(&rows[0].id)
        .await
        .expect("complete pending delivery before SM prune retry");
    assert_eq!(
        restarted
            .insert_fenced_and_prune_unacked(
                transient_row("alice@example.com", "retry after pending delivery"),
                "interrupted-stream",
                7,
            )
            .await
            .expect("completed handoff remains settled"),
        InsertOutcome::Inserted
    );
    assert!(restarted.list(&recipient).await.expect("list").is_empty());
    assert_eq!(
        restarted
            .insert_fenced_and_prune_unacked(
                transient_row("alice@example.com", "retry quota-rejected sequence"),
                "interrupted-stream",
                8,
            )
            .await
            .expect("quota rejection did not settle a new sequence"),
        InsertOutcome::Inserted
    );
    assert_eq!(restarted.list(&recipient).await.expect("list").len(), 1);
}

#[tokio::test]
async fn sqlite_portable_promotion_retry_survives_restart_and_delivery() {
    let directory = tempfile::tempdir().expect("promotion handoff directory");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("handoff.db").display()
    );
    portable_promotion_retry_survives_restart_and_delivery(&database_url).await;
}

#[tokio::test]
async fn portable_orphan_receipt_gc_proves_separate_source_absent() {
    use waddle_xmpp::stream_management::persistence::{PersistedSession, SmPersistenceStorage};
    use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
    let pending = DatabasePendingDeliveryStorage::open(None, QuotaPolicy::Unlimited)
        .await
        .expect("independent pending database");
    let source = Arc::new(
        crate::sm_persistence::DatabaseSmPersistence::open(None)
            .await
            .expect("independent canonical SM database"),
    );
    let stream = SmSessionId::new("separate-database-source");
    source
        .upsert_session(PersistedSession {
            stream_id: stream.clone(),
            user_id: "alice".to_owned(),
            jid: full("alice@example.com/phone"),
            occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            inbound_count: 0,
            outbound_count: 1,
            last_acked: 0,
            replay_gap_through: None,
            max_resume_time: Some(0),
            detached_at: Utc::now(),
            max_resume_duration: std::time::Duration::ZERO,
            carbons_enabled: false,
            roster_interested: false,
            blocklist_interested: false,
            presence_available: false,
            presence_show: None,
            presence_status: None,
            presence_priority: 0,
            presence_payloads: Vec::new(),
        })
        .await
        .expect("canonical inventory row");
    pending
        .insert_fenced_and_prune_unacked(
            transient_row("alice@example.com", "retained handoff"),
            stream.as_str(),
            1,
        )
        .await
        .expect("portable transfer receipt");
    let registry = InMemorySmSessionRegistry::new().with_persistence(source.clone());
    let candidates = pending
        .promotion_receipt_sources_before(i64::MAX, None, 16)
        .await
        .expect("candidate IDs");
    assert_eq!(candidates, vec![stream.clone()]);
    assert!(!registry
        .retire_orphaned_promotion_receipts(&stream, &pending)
        .await
        .expect("live source retained despite arbitrary age cutoff"));
    assert_eq!(
        pending
            .promotion_receipt_sources_before(i64::MAX, None, 16)
            .await
            .expect("receipt preserved"),
        candidates
    );
    // Simulate a crash after canonical retirement but before confirm_promotion.
    source
        .delete_session(&stream)
        .await
        .expect("canonical source retired");
    assert!(registry
        .retire_orphaned_promotion_receipts(&stream, &pending)
        .await
        .expect("source-proven orphan cleaned"));
    assert!(pending
        .promotion_receipt_sources_before(i64::MAX, None, 16)
        .await
        .expect("receipt removed")
        .is_empty());
    assert_eq!(
        pending
            .list(&bare("alice@example.com"))
            .await
            .expect("pending payload unaffected")
            .len(),
        1
    );
}
