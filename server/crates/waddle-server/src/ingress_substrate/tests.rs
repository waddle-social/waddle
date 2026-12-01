use super::substrate::{
    database_timeout_kind, gc_orphan_proof_batch, should_sweep_orphans, OrphanSweepStep,
    GC_BATCH_LIMIT, GC_CANDIDATES_POSTGRES, GC_CANDIDATES_SQLITE,
};
use super::{
    authority_tests, dialect_sql, discard_database_error, gc_expired_aliases, record_message,
    AliasGcBudget, AliasGcError, AliasGcFailure, AliasGcOutcome, AliasGcProgress, BareJid,
    Database, DatabaseDriver, DatabaseError, DatabaseTimeoutKind, DateTime, DbRetryClass,
    DeliveryKey, Digest, Duration, EffectReceiptKind, IngressOrdinal, IngressSubstrateError,
    Instant, MessageKey, MessageWriteOutcome, NormalizedTarget, Ordering, OriginId,
    PostgresIngressSubstrate, SemanticDigest, Sha256, SmIngressAppendKey, SmIngressId,
    SmIngressReceiptKind, StdDuration, TerminalizeOutcome, Uuid, WireHandledCount, ALIAS_RETENTION,
    EPOCH_GUARDED_TABLES, FAIL_ORPHAN_SWEEP, INGRESS_GUARDED_TABLES,
};
use crate::db::{DatabaseConfig, MigrationRunner};
use crate::ingress_substrate::EnteredTransaction;
use chrono::{TimeZone, Utc};
use sqlx::Connection;
use std::borrow::Cow;
use std::sync::Arc;
use tokio::sync::Barrier;
use waddle_xmpp::ingress::{AliasOutcome, AliasResolution};

fn gc_budget() -> AliasGcBudget {
    AliasGcBudget {
        deadline: Instant::now() + StdDuration::from_secs(30),
        lock_timeout: StdDuration::from_secs(5),
        statement_timeout: StdDuration::from_secs(10),
        scan_timeout: StdDuration::from_secs(10),
        progress: AliasGcProgress::default(),
    }
}

async fn seed_gc_proofs(db: &Database, key: MessageKey, count: usize) {
    let mut tx = db.begin_immediate().await.expect("seed transaction");
    for index in 0..count {
        tx.execute(
                "INSERT INTO sm_ingress_appends (message_key, receipt_kind, semantic_identity_hash, resource, accepting_stream_id, sequence, appended_at_ms, custody_payload, original_receipt_at_ms, disposition) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                crate::db_params![key.to_storage().to_string(), 1i64, vec![7u8; 32], format!("gc@example.test/resource-{index:04}"), "retired-stream", 1i64, 0i64, crate::sm_persistence::codec::serialize_stanza(&waddle_xmpp::Stanza::Message(xmpp_parsers::message::Message::new(None))).expect("serialize custody"), 0i64, 1i64],
            ).await.expect("seed proof");
    }
    tx.commit().await.expect("commit proofs");
}

async fn gc_proof_count(db: &Database) -> i64 {
    let connection = db.guard().await.expect("read proofs");
    let mut rows = connection
        .query("SELECT COUNT(*) FROM sm_ingress_appends", ())
        .await
        .expect("count proofs");
    rows.next()
        .await
        .expect("read count")
        .expect("count row")
        .get(0)
        .expect("decode count")
}

async fn orphan_gc_reclaims_bounded_batches(db: &Database) {
    // Multiple proofs for the SAME message catch incorrectly bounding keys
    // instead of proof rows, and force a second sweep batch.
    seed_gc_proofs(db, MessageKey::new(), GC_BATCH_LIMIT + 1).await;
    let budget = gc_budget();
    assert!(matches!(
        gc_orphan_proof_batch(db, &budget).await.expect("batch"),
        OrphanSweepStep::Advanced { deleted } if deleted == GC_BATCH_LIMIT
    ));
    assert_eq!(gc_proof_count(db).await, 1);
    let outcome = gc_expired_aliases(db, timestamp(7), budget.clone())
        .await
        .expect("GC");
    assert_eq!(
        outcome,
        AliasGcOutcome {
            deleted_messages: 0,
            deleted_orphan_proofs: 1,
            completed: true
        }
    );
    assert_eq!(budget.progress.committed_orphan_proofs(), 1);
    assert_eq!(gc_proof_count(db).await, 0);
}

async fn orphan_gc_preserves_live_parent(db: &Database) {
    let key = MessageKey::new();
    let mut tx = EnteredTransaction::from_fixture_transaction(
        db.begin_immediate().await.expect("begin canonical insert"),
    );
    record_message(&mut tx, key, &digest(1), None)
        .await
        .expect("live canonical parent");
    tx.commit().await.expect("commit parent");
    seed_gc_proofs(db, key, 1).await;
    seed_gc_proofs(db, MessageKey::new(), 1).await;
    let outcome = gc_expired_aliases(db, timestamp(7), gc_budget())
        .await
        .expect("GC");
    assert_eq!(
        outcome,
        AliasGcOutcome {
            deleted_messages: 0,
            deleted_orphan_proofs: 1,
            completed: true
        }
    );
    assert_eq!(gc_proof_count(db).await, 1);
    let connection = db.guard().await.expect("read retained proof");
    let mut rows = connection
        .query("SELECT message_key FROM sm_ingress_appends", ())
        .await
        .expect("retained proof");
    let retained: String = rows
        .next()
        .await
        .expect("read row")
        .expect("proof row")
        .get(0)
        .expect("message key");
    assert_eq!(retained, key.to_storage().to_string());
}

async fn orphan_gc_expired_budget_preserves_proofs(db: &Database) {
    seed_gc_proofs(db, MessageKey::new(), 1).await;
    let budget = AliasGcBudget {
        deadline: Instant::now(),
        ..gc_budget()
    };
    assert!(matches!(
        gc_orphan_proof_batch(db, &budget)
            .await
            .expect("expired batch"),
        OrphanSweepStep::BudgetExpired { deleted: 0 }
    ));
    let outcome = gc_expired_aliases(db, timestamp(7), budget.clone())
        .await
        .expect("GC");
    assert_eq!(
        outcome,
        AliasGcOutcome {
            deleted_messages: 0,
            deleted_orphan_proofs: 0,
            completed: false
        }
    );
    assert_eq!(budget.progress.committed_orphan_proofs(), 0);
    assert_eq!(gc_proof_count(db).await, 1);
}

async fn orphan_gc_retains_pending_custody(db: &Database) {
    let key = MessageKey::new();
    seed_gc_proofs(db, key, 1).await;
    db.guard()
        .await
        .expect("connection")
        .execute(
            "UPDATE sm_ingress_appends SET disposition = 0 WHERE message_key = ?",
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .expect("pending custody");
    let outcome = gc_expired_aliases(db, timestamp(7), gc_budget())
        .await
        .expect("GC");
    assert_eq!(outcome.deleted_orphan_proofs, 0);
    assert_eq!(
        gc_proof_count(db).await,
        1,
        "orphaned payload remains recoverable"
    );
    db.guard()
        .await
        .expect("connection")
        .execute(
            "UPDATE sm_ingress_appends SET disposition = 1 WHERE message_key = ?",
            crate::db_params![key.to_storage().to_string()],
        )
        .await
        .expect("ack custody");
    let outcome = gc_expired_aliases(db, timestamp(7), gc_budget())
        .await
        .expect("GC after ack");
    assert_eq!(outcome.deleted_orphan_proofs, 1);
    assert_eq!(gc_proof_count(db).await, 0);
}

#[tokio::test]
async fn sqlite_orphan_gc_retains_pending_custody() {
    let db = Database::in_memory("custody-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_retains_pending_custody(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_reclaims_bounded_batches() {
    let db = Database::in_memory("orphan-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_reclaims_bounded_batches(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_preserves_live_parent() {
    let db = Database::in_memory("orphan-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_preserves_live_parent(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_expired_budget_preserves_proofs() {
    let db = Database::in_memory("orphan-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_expired_budget_preserves_proofs(&db).await;
}

async fn seed_healthy_gc_proofs(db: &Database, count: usize) -> MessageKey {
    let key = MessageKey::from_storage(Uuid::from_u128(1));
    let mut tx = EnteredTransaction::from_fixture_transaction(
        db.begin_immediate().await.expect("begin healthy parent"),
    );
    record_message(&mut tx, key, &digest(1), None)
        .await
        .expect("healthy parent");
    tx.commit().await.expect("commit healthy parent");
    seed_gc_proofs(db, key, count).await;
    key
}

async fn orphan_gc_advances_across_healthy_windows(db: &Database) {
    let healthy_count = GC_BATCH_LIMIT * 3;
    seed_healthy_gc_proofs(db, healthy_count).await;
    let late = MessageKey::from_storage(Uuid::from_u128(u128::MAX));
    seed_gc_proofs(db, late, 1).await;
    let budget = gc_budget();
    // Each window examines at most `GC_BATCH_LIMIT` rows and advances the
    // cursor by exactly that much, whether or not any of them were orphans.
    // A filter-limited scan would instead examine the whole table looking
    // for matches, which is what could never finish under the scan timeout.
    for page in 0..3 {
        let step = gc_orphan_proof_batch(db, &budget)
            .await
            .expect("healthy window");
        assert!(matches!(step, OrphanSweepStep::Advanced { deleted: 0 }));
        assert_eq!(gc_proof_count(db).await, healthy_count as i64 + 1);
        let position = budget.progress.orphan_cursor.lock().await.clone();
        let key = position.as_ref().expect("full window retains cursor");
        assert_eq!(
            key.resource.to_string(),
            format!(
                "gc@example.test/resource-{:04}",
                (page + 1) * GC_BATCH_LIMIT - 1
            )
        );
    }
    let step = gc_orphan_proof_batch(db, &budget)
        .await
        .expect("late orphan window");
    assert!(matches!(step, OrphanSweepStep::Finished { deleted: 1 }));
    assert_eq!(gc_proof_count(db).await, healthy_count as i64);

    // One pass drains the whole traversal within its budget rather than a
    // single window. Windowing at one-per-pass would traverse at roughly
    // `GC_BATCH_LIMIT` rows per coordinator backoff, which time-ordered
    // UUIDv7 keys can outrun, leaving an orphan behind an ever-growing tail.
    let late = MessageKey::from_storage(Uuid::from_u128(u128::MAX - 1));
    seed_gc_proofs(db, late, 1).await;
    let drained = gc_budget();
    let outcome = gc_expired_aliases(db, timestamp(7), drained.clone())
        .await
        .expect("single draining pass");
    assert_eq!(outcome.deleted_orphan_proofs, 1);
    assert_eq!(outcome.deleted_messages, 0);
    assert!(outcome.completed);
    assert_eq!(drained.progress.committed_orphan_proofs(), 1);
    assert_eq!(gc_proof_count(db).await, healthy_count as i64);
}

async fn orphan_gc_expired_first_window_is_not_traversal_completion(db: &Database) {
    seed_healthy_gc_proofs(db, GC_BATCH_LIMIT).await;
    let budget = AliasGcBudget {
        deadline: Instant::now(),
        ..gc_budget()
    };
    // The cursor is `None` here both because nothing ran and because a short
    // window would have reset it. Only the step distinguishes them, and
    // reporting completion would cost the coordinator its prompt partial
    // continuation, leaving reclamation to the next periodic tick.
    let step = gc_orphan_proof_batch(db, &budget)
        .await
        .expect("expired budget is not an error");
    assert!(matches!(
        step,
        OrphanSweepStep::BudgetExpired { deleted: 0 }
    ));
    assert!(budget.progress.orphan_cursor.lock().await.is_none());
}

async fn orphan_sweep_is_skipped_when_it_cannot_find_anything(db: &Database) {
    // First pass sweeps: a fresh process has never swept, so it is due.
    let budget = gc_budget();
    let first = gc_expired_aliases(db, timestamp(7), budget.clone())
        .await
        .expect("first pass sweeps");
    assert!(first.completed);

    // An orphan appears after that sweep, with no canonical row reclaimed.
    seed_gc_proofs(db, MessageKey::new(), 1).await;
    let quiet = gc_expired_aliases(db, timestamp(7), budget.fresh_progress_pass())
        .await
        .expect("quiet pass");
    assert!(quiet.completed);
    assert_eq!(quiet.deleted_orphan_proofs, 0);
    // Deliberate: nothing waits on an orphan, so an idle pass does not pay a
    // transaction to look for one. The interval reclaims it later.
    assert_eq!(gc_proof_count(db).await, 1);
}

#[tokio::test]
async fn orphan_sweep_gate_admits_only_passes_that_can_find_something() {
    let budget = gc_budget();
    // A fresh process has never swept, so the first pass is due even idle.
    assert!(should_sweep_orphans(&budget).await);
    // Being admitted ARMS the sweep; it stays owed until a traversal
    // finishes, so a retry after an interrupted pass is still admitted.
    assert!(should_sweep_orphans(&budget).await);
    // Finishing a traversal is what clears it and restarts the interval.
    budget
        .progress
        .orphan_sweep_pending
        .store(false, Ordering::Release);
    *budget.progress.orphan_swept_at.lock().await = Some(Instant::now());
    assert!(!should_sweep_orphans(&budget).await);
    // A reclaimed canonical row re-arms it regardless of the interval.
    budget.progress.mark_orphan_sweep_pending();
    assert!(should_sweep_orphans(&budget).await);

    // Mid-traversal always continues: parking a cursor would defeat the
    // paging that keeps each window bounded.
    let mid = gc_budget();
    *mid.progress.orphan_swept_at.lock().await = Some(Instant::now());
    *mid.progress.orphan_cursor.lock().await = Some(SmIngressAppendKey {
        message_key: MessageKey::new(),
        kind: SmIngressReceiptKind::from_storage(3),
        semantic_identity_hash: [7; 32],
        resource: "gc@example.test/resource".parse().expect("resource"),
    });
    assert!(should_sweep_orphans(&mid).await);
}

#[tokio::test]
async fn an_owed_sweep_survives_a_pass_that_never_reached_the_ledger() {
    let budget = gc_budget();
    // Admit a pass, then end it before the traversal finished.
    assert!(should_sweep_orphans(&budget).await);
    // A production retry carries fresh pass-local counters over the same
    // shared state, so nothing in the retry itself says a sweep is owed.
    let retry = budget.fresh_progress_pass();
    assert_eq!(retry.progress.committed_orphan_proofs(), 0);
    assert!(retry.progress.orphan_cursor.lock().await.is_none());
    // It is still owed, so the retry sweeps rather than waiting out the
    // interval with orphans already on the floor.
    assert!(should_sweep_orphans(&retry).await);
}

#[tokio::test]
async fn a_deletion_arms_the_sweep_even_when_its_pass_runs_out_of_budget() {
    let budget = gc_budget();
    // Consume the startup allowance so only the deletion can arm it.
    assert!(should_sweep_orphans(&budget).await);
    budget
        .progress
        .orphan_sweep_pending
        .store(false, Ordering::Release);
    *budget.progress.orphan_swept_at.lock().await = Some(Instant::now());
    assert!(!should_sweep_orphans(&budget).await);

    // A canonical phase that reclaims rows and then runs out of budget marks
    // the sweep owed before returning, because its retry cannot see the
    // deletion in its own fresh counters.
    budget.progress.mark_orphan_sweep_pending();
    let retry = budget.fresh_progress_pass();
    assert!(should_sweep_orphans(&retry).await);
}

async fn orphan_gc_failure_does_not_fail_the_pass(db: &Database) {
    let healthy = GC_BATCH_LIMIT * 2;
    seed_healthy_gc_proofs(db, healthy).await;
    let budget = gc_budget();
    // The pass must report incomplete, never `Err`: the maintenance pass that
    // wraps it maps a failed GC phase onto `MaintenanceOutcome::Failed`, which
    // also governs the unrelated recovery phase's accounting and backoff. A
    // sweep of rows nothing is waiting on must not drag recovery down.
    let outcome = FAIL_ORPHAN_SWEEP
        .scope(true, gc_expired_aliases(db, timestamp(7), budget.clone()))
        .await
        .expect("sweep failure must not fail the pass");
    assert!(!outcome.completed);
    assert_eq!(outcome.deleted_orphan_proofs, 0);
    assert_eq!(gc_proof_count(db).await, healthy as i64);
    // The next pass is unaffected and completes the traversal normally.
    let recovered = gc_expired_aliases(db, timestamp(7), gc_budget())
        .await
        .expect("later pass runs normally");
    assert!(recovered.completed);
}

async fn orphan_gc_wraps_after_healthy_traversal(db: &Database) {
    let healthy_count = GC_BATCH_LIMIT * 2;
    seed_healthy_gc_proofs(db, healthy_count).await;
    let budget = gc_budget();
    // A draining pass walks every window and resets the traversal at the end.
    let outcome = gc_expired_aliases(db, timestamp(7), budget.clone())
        .await
        .expect("full healthy traversal");
    assert!(outcome.completed);
    assert_eq!(outcome.deleted_orphan_proofs, 0);
    assert!(budget.progress.orphan_cursor.lock().await.is_none());
    // A proof landing before the traversal's old position is still reclaimed,
    // because the reset sends the next pass back to the beginning.
    let early = MessageKey::from_storage(Uuid::nil());
    seed_gc_proofs(db, early, 1).await;
    let wrapped = gc_budget();
    let outcome = gc_expired_aliases(db, timestamp(7), wrapped.clone())
        .await
        .expect("wrapped traversal");
    assert_eq!(outcome.deleted_orphan_proofs, 1);
    assert_eq!(outcome.deleted_messages, 0);
    assert!(outcome.completed);
    assert_eq!(gc_proof_count(db).await, healthy_count as i64);
}

#[tokio::test]
async fn sqlite_orphan_gc_advances_across_healthy_windows() {
    let db = Database::in_memory("orphan-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_advances_across_healthy_windows(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_expired_first_window_is_not_traversal_completion() {
    let db = Database::in_memory("orphan-gc-expired-first")
        .await
        .expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_expired_first_window_is_not_traversal_completion(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_sweep_is_skipped_when_it_cannot_find_anything() {
    let db = Database::in_memory("orphan-gate-skip")
        .await
        .expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_sweep_is_skipped_when_it_cannot_find_anything(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_failure_does_not_fail_the_pass() {
    let db = Database::in_memory("orphan-gc-failure")
        .await
        .expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_failure_does_not_fail_the_pass(&db).await;
}

#[tokio::test]
async fn sqlite_orphan_gc_wraps_after_healthy_traversal() {
    let db = Database::in_memory("orphan-gc").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    orphan_gc_wraps_after_healthy_traversal(&db).await;
}

async fn descendant_test_uow(db: &Database) -> crate::ingress_uow::IngressUnitOfWork {
    let config = crate::config::LineageConfig {
        deployment_uuid: Some(
            "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001"
                .parse()
                .expect("deployment UUID"),
        ),
        action: None,
    };
    crate::db::lineage::enroll(db, &config)
        .await
        .expect("enroll fixture");
    crate::ingress_uow::IngressUnitOfWork::open(db.clone(), config).expect("open UoW")
}

async fn descendants_hold_canonical_evidence_until_every_provider_settles(db: &Database) {
    use crate::ingress_uow::{
        CanonicalMessageRepository, DeliveryEffectRepository, EffectDeliveryBinding,
        EffectDescendantRepository, EffectIntentRepository, EffectReceiptRepository,
    };
    use waddle_xmpp::ingress::{IngressEffectIntent, IngressEffectKey};
    let uow = descendant_test_uow(db).await;
    let store = PostgresIngressSubstrate::open(db.clone()).expect("store");
    let key = MessageKey::new();
    let recipient: BareJid = "target@example.com".parse().expect("recipient");
    let effect = IngressEffectIntent::Extension {
        recipient: recipient.clone(),
        stanza_id: waddle_xmpp_core::xep0359::StanzaId::new("canonical", recipient.clone().into()),
    };
    let semantic = effect.semantic_key();
    let candidate = Uuid::new_v4();
    let first_provider = Uuid::new_v4();
    let last_provider = Uuid::new_v4();
    let terminal_at = timestamp(1);
    let mut tx = uow.begin().await.expect("begin");
    let alias = OriginId::new("descendant-dedup-origin");
    assert_eq!(
        CanonicalMessageRepository::resolve_and_record_alias(
            &mut tx,
            &sender(),
            &target(),
            &alias,
            &digest(1),
            || key,
        )
        .await
        .expect("canonical alias"),
        inserted(key)
    );
    EffectIntentRepository::reconcile(&mut tx, key, &[effect], false)
        .await
        .expect("intent");
    let binding = DeliveryEffectRepository::bind_effect(&mut tx, key, &semantic)
        .await
        .expect("bind");
    let EffectDeliveryBinding::Bound(delivery) = binding else {
        panic!("extension is supported");
    };
    // A different target cannot borrow the accepted message's authority.
    assert!(matches!(
        DeliveryEffectRepository::bind_effect(
            &mut tx,
            key,
            &IngressEffectKey::Extension("foreign@example.com".parse().expect("foreign"))
        )
        .await,
        Err(crate::ingress_uow::IngressUowError::EffectIntentConflict)
    ));
    EffectDescendantRepository::attach(&mut tx, key, &semantic, candidate)
        .await
        .expect("candidate custody");
    let hash: [u8; 32] = Sha256::digest(semantic.storage_identity().as_bytes()).into();
    EffectReceiptRepository::record_receipt(
        &mut tx,
        key,
        EffectReceiptKind::from_storage(semantic.storage_kind()),
        &hash,
    )
    .await
    .expect("canonical receipt");
    CanonicalMessageRepository::terminalize(&mut tx, key, terminal_at)
        .await
        .expect("terminal");
    tx.commit().await.expect("commit");
    assert_eq!(
        store
            .gc_expired_aliases(terminal_at + Duration::days(20), gc_budget())
            .await
            .expect("pending candidate GC")
            .deleted_messages,
        0
    );
    let mut tx = uow.begin().await.expect("fanout");
    EffectDescendantRepository::copy(&mut tx, candidate, first_provider)
        .await
        .expect("first provider ancestry");
    EffectDescendantRepository::copy(&mut tx, candidate, last_provider)
        .await
        .expect("last provider ancestry");
    EffectDescendantRepository::settle_all(&mut tx, candidate, terminal_at + Duration::days(21))
        .await
        .expect("candidate accepted");
    EffectDescendantRepository::settle_all(
        &mut tx,
        first_provider,
        terminal_at + Duration::days(21),
    )
    .await
    .expect("first provider settles");
    tx.commit().await.expect("commit fanout");
    assert_eq!(
        store
            .gc_expired_aliases(terminal_at + Duration::days(40), gc_budget())
            .await
            .expect("pending final provider GC")
            .deleted_messages,
        0
    );
    let mut tx = uow.begin().await.expect("binding replay");
    assert_eq!(
        CanonicalMessageRepository::resolve_and_record_alias(
            &mut tx,
            &sender(),
            &target(),
            &alias,
            &digest(1),
            MessageKey::new,
        )
        .await
        .expect("alias still deduplicates with pending descendant"),
        existing(key)
    );
    assert_eq!(
        DeliveryEffectRepository::lookup(&mut tx, delivery)
            .await
            .expect("lookup retained binding"),
        Some(key)
    );
    assert_eq!(
        DeliveryEffectRepository::bind_effect(&mut tx, key, &semantic)
            .await
            .expect("same-key replay"),
        binding
    );
    let settled = terminal_at + Duration::days(41);
    EffectDescendantRepository::settle_all(&mut tx, last_provider, settled)
        .await
        .expect("last provider settles");
    tx.commit().await.expect("settled");
    assert_eq!(
        store
            .gc_expired_aliases(
                settled + ALIAS_RETENTION - Duration::microseconds(1),
                gc_budget()
            )
            .await
            .expect("full tail")
            .deleted_messages,
        0
    );
    assert_eq!(
        store
            .gc_expired_aliases(settled + ALIAS_RETENTION, gc_budget())
            .await
            .expect("exact tail boundary")
            .deleted_messages,
        1
    );
    let mut tx = uow.begin().await.expect("reclaimed");
    assert_eq!(
        DeliveryEffectRepository::lookup(&mut tx, delivery)
            .await
            .expect("lookup gone binding"),
        None
    );
    tx.commit().await.expect("commit read");
}

#[tokio::test]
async fn sqlite_descendants_hold_canonical_evidence_until_every_provider_settles() {
    let db = Database::in_memory("descendant-retention")
        .await
        .expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    descendants_hold_canonical_evidence_until_every_provider_settles(&db).await;
}

async fn last_sm_reference_starts_a_fresh_full_retention_tail(db: &Database) {
    use crate::ingress_uow::{CanonicalMessageRepository, SmIngressRepository};
    let uow = descendant_test_uow(db).await;
    let store = PostgresIngressSubstrate::open(db.clone()).expect("store");
    let key = MessageKey::new();
    let sm = SmIngressId::new();
    let now = Utc::now();
    let mut stream_tx = store.begin().await.expect("stream fixture");
    authority_tests::insert_stream(&mut stream_tx, sm).await;
    stream_tx.commit().await.expect("stream fixture commit");
    let mut tx = uow.begin().await.expect("begin");
    CanonicalMessageRepository::record_message(&mut tx, key, &digest(1), None)
        .await
        .expect("message");
    SmIngressRepository::insert_sm_ref(
        &mut tx,
        sm,
        IngressOrdinal::FIRST,
        WireHandledCount::from_storage(1),
        key,
    )
    .await
    .expect("SM custody");
    CanonicalMessageRepository::terminalize(&mut tx, key, now - Duration::days(20))
        .await
        .expect("terminal");
    tx.commit().await.expect("commit");
    assert_eq!(
        store
            .gc_expired_aliases(now, gc_budget())
            .await
            .expect("live SM ref GC")
            .deleted_messages,
        0
    );
    let mut tx = uow.begin().await.expect("retire stream");
    SmIngressRepository::delete_stream_ref(&mut tx, sm, IngressOrdinal::FIRST)
        .await
        .expect("last reference settles");
    tx.commit().await.expect("retire");
    assert_eq!(
        store
            .gc_expired_aliases(now + ALIAS_RETENTION - Duration::seconds(1), gc_budget())
            .await
            .expect("fresh full tail")
            .deleted_messages,
        0
    );
    assert_eq!(
        store
            .gc_expired_aliases(
                Utc::now() + ALIAS_RETENTION + Duration::seconds(1),
                gc_budget()
            )
            .await
            .expect("after fresh tail")
            .deleted_messages,
        1
    );
}

#[tokio::test]
async fn sqlite_last_sm_reference_starts_a_fresh_full_retention_tail() {
    let db = Database::in_memory("sm-retention").await.expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    last_sm_reference_starts_a_fresh_full_retention_tail(&db).await;
}

async fn legacy_terminal_rows_start_the_tail_at_adoption_without_fake_proof(db: &Database) {
    let uow = descendant_test_uow(db).await;
    let store = PostgresIngressSubstrate::open(db.clone()).expect("store");
    let key = MessageKey::new();
    let now = timestamp(9);
    let mut tx = uow.begin().await.expect("legacy fixture");
    crate::ingress_uow::CanonicalMessageRepository::record_message(&mut tx, key, &digest(1), None)
        .await
        .expect("legacy message");
    tx.commit().await.expect("canonical fixture commit");
    let mut tx = store.begin().await.expect("legacy fixture mutation");
    // Simulate a pre-V1025 row: terminal means receipts, never retention.
    tx.execute(
        dialect_sql(
            db.driver(),
            "UPDATE ingress_messages SET terminal_at = ?::timestamptz WHERE message_key = ?::uuid",
            "UPDATE ingress_messages SET terminal_at = ? WHERE message_key = ?",
        ),
        crate::db_params![
            (now - Duration::days(20)).to_rfc3339(),
            key.to_storage().to_string()
        ],
    )
    .await
    .expect("legacy terminal");
    tx.commit().await.expect("legacy commit");
    assert_eq!(
        store
            .gc_expired_aliases(now, gc_budget())
            .await
            .expect("adopt without deletion")
            .deleted_messages,
        0
    );
    assert_eq!(
        store
            .gc_expired_aliases(
                now + ALIAS_RETENTION - Duration::microseconds(1),
                gc_budget()
            )
            .await
            .expect("full adoption tail")
            .deleted_messages,
        0
    );
    assert_eq!(
        store
            .gc_expired_aliases(now + ALIAS_RETENTION, gc_budget())
            .await
            .expect("exact adoption tail")
            .deleted_messages,
        1
    );
}

#[tokio::test]
async fn sqlite_legacy_terminal_rows_start_the_tail_at_adoption_without_fake_proof() {
    let db = Database::in_memory("legacy-retention")
        .await
        .expect("SQLite");
    MigrationRunner::single().run(&db).await.expect("migrate");
    legacy_terminal_rows_start_the_tail_at_adoption_without_fake_proof(&db).await;
}

#[test]
fn storage_codecs_round_trip_full_range_values_and_uuid_keys() {
    let ordinal = IngressOrdinal::from_storage(u64::MAX)
        .expect("u64::MAX is a valid persisted ingress ordinal");
    assert_eq!(ordinal.to_storage(), u64::MAX);
    assert!(IngressOrdinal::from_storage(0).is_err());

    let uuid =
        Uuid::parse_str("018e68e7-6a5f-7d4d-a0bc-64dc70a9ce10").expect("fixture UUID is valid");
    assert_eq!(MessageKey::from_storage(uuid).to_storage(), uuid);
    assert_eq!(DeliveryKey::from_storage(uuid).to_storage(), uuid);
    assert_eq!(SmIngressId::from_storage(uuid).to_storage(), uuid);

    for target in [
        NormalizedTarget::Absent,
        NormalizedTarget::Bare(
            "romeo@example.com"
                .parse()
                .expect("fixture is a valid bare JID"),
        ),
        NormalizedTarget::Full(
            "romeo@example.com/phone"
                .parse()
                .expect("fixture is a valid full JID"),
        ),
    ] {
        let storage = target.to_storage();
        assert_eq!(
            NormalizedTarget::from_storage(storage.kind(), storage.jid()),
            Ok(target),
            "target codec must round trip every variant"
        );
    }
}

#[derive(Debug)]
struct FakePgError(&'static str);

impl std::fmt::Display for FakePgError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "fake pg error {}", self.0)
    }
}

impl std::error::Error for FakePgError {}

impl sqlx::error::DatabaseError for FakePgError {
    fn message(&self) -> &str {
        "fake pg error"
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(self.0))
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
}

fn fake_database_error(code: &'static str) -> DatabaseError {
    DatabaseError::Internal(sqlx::Error::Database(Box::new(FakePgError(code))))
}

async fn race_alias(
    store: PostgresIngressSubstrate,
    sender: BareJid,
    target: NormalizedTarget,
    origin: OriginId,
    digest: SemanticDigest,
    start: Arc<Barrier>,
) -> Result<AliasResolution, IngressSubstrateError> {
    let mut tx = store.begin().await?;
    start.wait().await;
    let result = store
        .resolve_and_record_alias(&mut tx, &sender, &target, &origin, &digest, MessageKey::new)
        .await?;
    tx.commit().await.map_err(discard_database_error)?;
    Ok(result)
}

fn inserted(key: MessageKey) -> AliasResolution {
    AliasResolution::Aliased(AliasOutcome::Inserted(key))
}

fn existing(key: MessageKey) -> AliasResolution {
    AliasResolution::Aliased(AliasOutcome::Existing(key))
}

fn digest(byte: u8) -> SemanticDigest {
    SemanticDigest::from_storage(1, [byte; 32]).expect("valid semantic digest fixture")
}

fn sender() -> BareJid {
    "romeo@example.com"
        .parse()
        .expect("fixture is a valid bare JID")
}

fn target() -> NormalizedTarget {
    NormalizedTarget::Full(
        "juliet@example.com/laptop"
            .parse()
            .expect("fixture is a valid full JID"),
    )
}

fn timestamp(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, second)
        .single()
        .expect("fixture timestamp is valid")
}
