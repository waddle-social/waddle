//! Portable promotion keeps its transfer receipt independently of pending delivery.

use super::{
    bare, full, transient_row, Arc, Database, DatabaseDriver, DatabasePendingDeliveryStorage,
    InsertOutcome, PendingDeliveryStorage, QuotaPolicy, SmSessionId, Utc,
};

async fn receipt_schema_migration_and_confirmation(database: Database) {
    database.guard().await.expect("database guard").execute(
        "CREATE TABLE pending_delivery_sm_promotions (origin_stream_id TEXT NOT NULL, sequence BIGINT NOT NULL, PRIMARY KEY (origin_stream_id, sequence))",
        (),
    ).await.expect("legacy receipt schema");
    database.guard().await.expect("database guard").execute(
        "INSERT INTO pending_delivery_sm_promotions (origin_stream_id, sequence) VALUES ('legacy-source', 1)", (),
    ).await.expect("legacy receipt");
    let storage =
        DatabasePendingDeliveryStorage::from_database(database.clone(), QuotaPolicy::Unlimited)
            .await
            .expect("migrate receipt table");
    let mut rows = database.guard().await.expect("guard").query(
        "SELECT created_at_ms FROM pending_delivery_sm_promotions WHERE origin_stream_id = 'legacy-source'", (),
    ).await.expect("read migrated stamp");
    assert_eq!(
        rows.next()
            .await
            .expect("row read")
            .expect("legacy row")
            .get::<i64>(0)
            .expect("stamp"),
        0
    );
    let before = crate::time::now_ms();
    let pending = transient_row("alice@example.com", "new portable handoff");
    storage
        .insert_fenced_and_prune_unacked(pending, "new-source", 3)
        .await
        .expect("insert new receipt");
    let mut rows = database.guard().await.expect("guard").query(
        "SELECT created_at_ms FROM pending_delivery_sm_promotions WHERE origin_stream_id = 'new-source'", (),
    ).await.expect("read new stamp");
    assert!(
        rows.next()
            .await
            .expect("row read")
            .expect("new row")
            .get::<i64>(0)
            .expect("stamp")
            >= before
    );
    assert_eq!(
        storage
            .promotion_receipt_sources_before(0, None, 8)
            .await
            .expect("legacy candidates"),
        vec![SmSessionId::new("legacy-source")]
    );
    let first = storage
        .promotion_receipt_sources_before(i64::MAX, None, 1)
        .await
        .expect("first page");
    assert_eq!(first, vec![SmSessionId::new("legacy-source")]);
    assert_eq!(
        storage
            .promotion_receipt_sources_before(i64::MAX, first.last(), 1)
            .await
            .expect("second page"),
        vec![SmSessionId::new("new-source")]
    );
    assert!(storage
        .promotion_receipt_sources_before(i64::MAX, None, 0)
        .await
        .expect("empty page")
        .is_empty());
    // Only the caller's canonical source retirement authorizes receipt removal.
    // Pending delivery survives that cleanup, and other stream receipts remain.
    storage
        .confirm_promotion(&SmSessionId::new("new-source"))
        .await
        .expect("confirm source retired");
    assert_eq!(
        storage
            .promotion_receipt_sources_before(i64::MAX, None, 8)
            .await
            .expect("remaining receipts"),
        first
    );
    assert_eq!(
        storage
            .list(&bare("alice@example.com"))
            .await
            .expect("pending custody")
            .len(),
        1
    );
    let restarted = DatabasePendingDeliveryStorage::from_database(database, QuotaPolicy::Unlimited)
        .await
        .expect("idempotent migration");
    assert_eq!(
        restarted
            .promotion_receipt_sources_before(i64::MAX, None, 8)
            .await
            .expect("receipts after restart"),
        first
    );
}

#[tokio::test]
async fn sqlite_receipt_schema_migration_and_confirmation() {
    receipt_schema_migration_and_confirmation(
        Database::in_memory("legacy_receipts")
            .await
            .expect("database"),
    )
    .await;
}
