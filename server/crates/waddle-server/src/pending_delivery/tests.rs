mod fenced_cleanup;
mod promotion_handoff;
mod recovery_storage;

use super::{
    async_trait, flush_for_resource, flush_for_resource_with_retry,
    resume_flush_for_resource_with_retry, Arc, ArchiveResolveError, ArchiveResolver, BareJid,
    ConnectionRegistry, Database, DatabaseDriver, DatabasePendingDeliveryStorage, FlushContext,
    FlushOutcome, FullJid, InsertOutcome, MamArchiveResolver, NullArchiveResolver,
    PendingDeliveryStorage, PendingDispatchGate, PendingDispatchReadiness, PendingRowId,
    PendingStorageError, QuotaPolicy, SmSessionId, Stanza, StanzaId, FLUSH_BATCH_SIZE,
};
use chrono::Utc;
use kameo::actor::{ActorRef, Spawn};
use std::collections::HashSet;
use waddle_xmpp::pending_delivery::storage::{InMemoryPendingDeliveryStorage, PendingClaimToken};
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow};
use waddle_xmpp::registry::UserRegistryActor;
use xmpp_parsers::message::{Message, MessageType};

fn bare(s: &str) -> BareJid {
    s.parse().expect("bare jid")
}

/// A fresh, empty actor-authoritative registry for
/// `sm_promotion::promote_session_unacked` (ADR-0017 Phase 3 Slice 9).
fn test_user_registry() -> ActorRef<UserRegistryActor> {
    UserRegistryActor::spawn(UserRegistryActor::new())
}

fn full(s: &str) -> FullJid {
    s.parse().expect("full jid")
}

fn transient_row(recipient: &str, body: &str) -> PendingRow {
    let mut m = Message::new(Some(recipient.parse::<jid::Jid>().expect("jid")));
    m.from = Some("bob@elsewhere/x".parse::<jid::Jid>().expect("jid"));
    m.type_ = MessageType::Chat;
    m.bodies
        .insert(xmpp_parsers::message::Lang(String::new()), body.to_string());
    PendingRow {
        id: PendingRowId::fresh(),
        recipient: bare(recipient),
        original_receipt_at: Utc::now(),
        payload: PendingPayload::Transient(Box::new(m)),
        flushed_in_session: None,
        outbound_sequence: None,
    }
}

fn archived_row(recipient: &str, archive_id: &str) -> PendingRow {
    let recipient_bare = bare(recipient);
    PendingRow {
        id: PendingRowId::fresh(),
        recipient: recipient_bare.clone(),
        original_receipt_at: Utc::now(),
        payload: PendingPayload::Archived(StanzaId::new(
            archive_id,
            jid::Jid::from(recipient_bare),
        )),
        flushed_in_session: None,
        outbound_sequence: None,
    }
}

fn message_xml(message: Message) -> String {
    let element: xmpp_parsers::minidom::Element = message.into();
    let mut buf = Vec::new();
    element.write_to(&mut buf).expect("serialize message");
    String::from_utf8(buf).expect("utf-8 xml")
}

fn transient_message_xml(recipient: &str, body: &str) -> String {
    let mut m = Message::new(Some(recipient.parse::<jid::Jid>().expect("jid")));
    m.from = Some("bob@elsewhere/x".parse::<jid::Jid>().expect("jid"));
    m.type_ = MessageType::Chat;
    m.bodies
        .insert(xmpp_parsers::message::Lang(String::new()), body.to_string());
    message_xml(m)
}

fn mam_query_frame_xml(recipient: &str, child_name: &str) -> String {
    let mut m = Message::new(Some(recipient.parse::<jid::Jid>().expect("jid")));
    m.from = Some("alice@example.com".parse::<jid::Jid>().expect("jid"));
    m.type_ = MessageType::Normal;
    let payload = match child_name {
        "result" => {
            xmpp_parsers::minidom::Element::builder("result", waddle_xmpp_core::mam::MAM_NS)
                .attr(minidom::rxml::xml_ncname!("queryid").to_owned(), "q1")
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), "archive-id-1")
                .append(
                    xmpp_parsers::minidom::Element::builder(
                        "forwarded",
                        waddle_xmpp_core::mam::FORWARD_NS,
                    )
                    .build(),
                )
                .build()
        }
        "fin" => xmpp_parsers::minidom::Element::builder("fin", waddle_xmpp_core::mam::MAM_NS)
            .append(
                xmpp_parsers::minidom::Element::builder("set", waddle_xmpp_core::mam::RSM_NS)
                    .build(),
            )
            .build(),
        other => {
            xmpp_parsers::minidom::Element::builder(other, waddle_xmpp_core::mam::MAM_NS).build()
        }
    };
    m.payloads.push(payload);
    message_xml(m)
}

fn transient_message_with_mam_payload_xml(recipient: &str, body: &str) -> String {
    let mut m = Message::new(Some(recipient.parse::<jid::Jid>().expect("jid")));
    m.from = Some("bob@elsewhere/x".parse::<jid::Jid>().expect("jid"));
    m.type_ = MessageType::Chat;
    m.bodies
        .insert(xmpp_parsers::message::Lang(String::new()), body.to_string());
    m.payloads.push(
        xmpp_parsers::minidom::Element::builder("result", waddle_xmpp_core::mam::MAM_NS)
            .attr(minidom::rxml::xml_ncname!("queryid").to_owned(), "q1")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "archive-id-1")
            .append(
                xmpp_parsers::minidom::Element::builder(
                    "forwarded",
                    waddle_xmpp_core::mam::FORWARD_NS,
                )
                .build(),
            )
            .build(),
    );
    message_xml(m)
}

#[tokio::test]
async fn flush_with_no_rows_is_noop() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    let registry = ConnectionRegistry::new();
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &full("alice@example.com/web"),
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: None,
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(
        (
            outcome.claimed,
            outcome.batches,
            outcome.pushed,
            outcome.unresolved,
            outcome.deferred_transient,
            outcome.deferred_ordering,
            outcome.dropped_blocked
        ),
        (0, 0, 0, 0, 0, 0, 0),
    );
    assert!(!outcome.has_retry_work());
}

#[tokio::test]
async fn flush_pushes_transient_rows_and_keeps_them_for_sm_ack() {
    // SM-enabled flush: rows are pushed but stay in storage
    // claimed by the SM session until `delete_acked_in_window` is
    // called by the SM ack handler.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    for body in ["one", "two"] {
        storage
            .insert(transient_row("alice@example.com", body))
            .await
            .unwrap();
    }

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);

    let sm_session = SmSessionId::new("sm-stream-uuid-1");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.claimed, 2);
    assert_eq!(outcome.pushed, 2);
    assert_eq!(outcome.unresolved, 0);

    let mut received = Vec::new();
    while let Ok(stanza) = rx.try_recv() {
        received.push(stanza);
    }
    assert_eq!(received.len(), 2);

    // Locked Q7b SM-ack lifecycle: rows stay in storage tagged
    // `flushed_in_session` after push; deletion happens on SM
    // `<a h>` ack via `delete_acked_in_window`, NOT on send.
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 2);
    let listed = storage.list(&bare("alice@example.com")).await.unwrap();
    for row in &listed {
        assert_eq!(
            row.flushed_in_session.as_ref(),
            Some(&sm_session),
            "row claimed by the recovering SM session until SM-ack"
        );
    }
    let row_ids: std::collections::HashSet<_> = received
        .iter()
        .filter_map(|o| o.pending_row_id.clone())
        .collect();
    assert_eq!(
        row_ids.len(),
        2,
        "every flush stanza carries its pending_row_id"
    );
}

#[tokio::test]
async fn flush_non_sm_session_deletes_on_push() {
    // Codex review on PR #358: when the recovering connection has
    // NOT enabled XEP-0198, the SM ack handler will never fire to
    // delete claimed rows. The flush function must fall back to
    // delete-on-push so the queue doesn't leak forever for non-SM
    // clients.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    for body in ["one", "two"] {
        storage
            .insert(transient_row("alice@example.com", body))
            .await
            .unwrap();
    }

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: None, // ← no SM session: delete-on-push fallback
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.claimed, 2);
    assert_eq!(outcome.pushed, 2);

    // Both messages were sent on the wire.
    let mut received = Vec::new();
    while let Ok(stanza) = rx.try_recv() {
        received.push(stanza);
    }
    assert_eq!(received.len(), 2);

    // Non-SM fallback: rows are deleted on Sent (no ack will ever
    // fire). Storage is empty.
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 0);
}

#[tokio::test]
async fn flush_releases_rows_when_no_push_succeeds() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "hi"))
        .await
        .unwrap();

    // No connection registered → send_to returns NotConnected.
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");

    let sm_session = SmSessionId::new("sm-stream-uuid-1");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.claimed, 1);
    assert_eq!(outcome.pushed, 0);
    // Row stays in storage but with flushed_in_session cleared so
    // a later flush can retry.
    let rows = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].flushed_in_session.is_none());
}

#[tokio::test]
async fn flush_drains_large_backlog_in_bounded_batches_with_concurrent_consumer() {
    // Issue #1220 regression: a backlog far larger than the recipient's
    // outbound mpsc capacity must flush completely without wedging. The flush
    // now claims and pushes in `FLUSH_BATCH_SIZE` chunks and backpressures on
    // the channel while a concurrent consumer (standing in for the recipient's
    // connection task) drains it. Before the fix the unbounded claim + tight
    // push loop ran inline ON that same connection task, so a backlog past the
    // 256-slot channel self-deadlocked. Here the consumer runs on its own task,
    // and the assertion that matters is that all rows arrive AND more than one
    // batch was drained.
    const ROWS: usize = 300;
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    for n in 0..ROWS {
        storage
            .insert(transient_row("alice@example.com", &format!("msg-{n}")))
            .await
            .unwrap();
    }

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    // Channel smaller than the backlog so an undrained flush would block.
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    registry.register(resource.clone(), tx);

    // Consumer drains concurrently, mirroring the recipient's connection task.
    let consumer = tokio::spawn(async move {
        let mut received = 0usize;
        while (rx.recv().await).is_some() {
            received += 1;
            if received == ROWS {
                break;
            }
        }
        received
    });

    let sm_session = SmSessionId::new("sm-stream-uuid-large");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;

    let received = consumer.await.unwrap();
    assert_eq!(outcome.claimed, ROWS as u32);
    assert_eq!(outcome.pushed, ROWS as u32);
    assert_eq!(received, ROWS);
    assert_eq!(
        outcome.batches,
        (ROWS as u32).div_ceil(FLUSH_BATCH_SIZE as u32),
        "large backlog drained in bounded FIFO batches"
    );
    assert_eq!(
        storage.count(&bare("alice@example.com")).await.unwrap(),
        ROWS as u32,
        "SM rows stay claimed until the recovering session acks"
    );
}

#[tokio::test]
async fn flush_owner_gated_sm_push_skips_mismatched_owner_and_releases_row() {
    // Issue #1220 review: the SM flush push is owner-gated so a same-full-JID
    // replacement racing in mid-flush cannot receive rows claimed under the
    // original session's stream id. A flush carrying a NON-matching owner
    // token must deliver nothing and release the row for the replacement's own
    // flush; the SAME flush with the live owner token delivers.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "hi"))
        .await
        .unwrap();
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let live_owner = registry.register(resource.clone(), tx); // the entry's real owner token
    let stale_owner = waddle_xmpp::registry::LocalConnectionBindingId::fresh(); // a DIFFERENT token
    let sm_session = SmSessionId::new("sm-owner");
    let recipient = bare("alice@example.com");

    let gated = flush_for_resource(
        &storage,
        &registry,
        &recipient,
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: Some(&stale_owner),
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(gated.claimed, 1);
    assert_eq!(gated.pushed, 0, "mismatched-owner SM push is gated out");
    assert!(
        rx.try_recv().is_err(),
        "nothing delivered when the owner token does not match"
    );
    let rows = storage.list(&recipient).await.unwrap();
    assert!(
        rows[0].flushed_in_session.is_none(),
        "gated-out row is released for the replacement's own flush"
    );

    // Same flush, live owner token: delivers.
    let delivered = flush_for_resource(
        &storage,
        &registry,
        &recipient,
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: Some(&live_owner),
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(delivered.pushed, 1, "matching owner token delivers");
    assert!(rx.try_recv().is_ok());
}

// ── DatabasePendingDeliveryStorage integration tests ────────────────

async fn assert_archive_ordered_pending_batches(storage: &DatabasePendingDeliveryStorage) {
    let recipient = bare("alice@example.com");
    let session = SmSessionId::new("ordered-pending");
    let first = storage
        .claim_archive_ordered_batch_for_session(
            &recipient,
            &session,
            &PendingClaimToken::fresh(),
            1,
        )
        .await
        .expect("claim first archive-ordered batch");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id.as_str(), "z-later-pending-id");
    storage
        .record_pushed_at(&first[0].id, 1)
        .await
        .expect("writer sequences first batch");
    let second = storage
        .claim_archive_ordered_batch_for_session(
            &recipient,
            &session,
            &PendingClaimToken::fresh(),
            1,
        )
        .await
        .expect("claim second archive-ordered batch");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id.as_str(), "a-earlier-pending-id");
    storage
        .record_pushed_at(&second[0].id, 2)
        .await
        .expect("writer sequences second batch");
    assert!(storage
        .claim_archive_ordered_batch_for_session(
            &recipient,
            &session,
            &PendingClaimToken::fresh(),
            1
        )
        .await
        .expect("claim exhausted archive-ordered batch")
        .is_empty());
    storage
        .release_claim(&session)
        .await
        .expect("release pending delivery claims");
    // The MAM resolver selects the newest archive position matching either
    // UID or stanza-id. An older exact UID cannot override that choice.
    storage
        .database()
        .guard()
        .await
        .expect("acquire fixture database connection")
        .execute(
            "INSERT INTO mam_messages (id, room_jid, stanza_id, archive_seq) VALUES (?, ?, ?, ?)",
            crate::db_params!["newer-match", "alice@example.com", "first", 3_i64],
        )
        .await
        .expect("insert newer matching archive position");
    let resolved_order = storage
        .claim_archive_ordered_batch_for_session(
            &recipient,
            &session,
            &PendingClaimToken::fresh(),
            2,
        )
        .await
        .expect("claim batch with resolved archive ordering");
    assert_eq!(
        resolved_order
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["a-earlier-pending-id", "z-later-pending-id"],
        "order must follow the archive row the resolver will actually replay"
    );
}

async fn assert_mixed_pending_order(storage: &DatabasePendingDeliveryStorage) {
    let recipient = bare("alice@example.com");
    let session = SmSessionId::new("mixed-pending");
    for id in [
        "0-first-transient",
        "m-middle-transient",
        "zz-last-transient",
    ] {
        let mut row = transient_row("alice@example.com", id);
        row.id = PendingRowId::new(id);
        storage
            .insert(row)
            .await
            .expect("insert transient pending row");
    }
    // The fixture has archive sequence 1 at row id z and sequence 2 at a.
    // Merge stream heads: transient m precedes archive head z, even though
    // its successor a has an earlier UUID. Canonical order wins that conflict.
    let skewed = [
        "0-first-transient",
        "m-middle-transient",
        "z-later-pending-id",
        "a-earlier-pending-id",
        "zz-last-transient",
    ];
    assert_mixed_claim_batches(storage, &recipient, &session, &skewed).await;

    // Without skew, preserve the mixed queue's FIFO positions across payload
    // kinds, including a transient between two archived rows.
    storage
        .database()
        .guard()
        .await
        .expect("acquire fixture database connection")
        .execute(
            "UPDATE mam_messages SET archive_seq = CASE id WHEN 'first' THEN 2 ELSE 1 END",
            (),
        )
        .await
        .expect("update fixture archive ordering");
    let fifo = [
        "0-first-transient",
        "a-earlier-pending-id",
        "m-middle-transient",
        "z-later-pending-id",
        "zz-last-transient",
    ];
    assert_mixed_claim_batches(storage, &recipient, &session, &fifo).await;
}

async fn assert_mixed_claim_batches(
    storage: &DatabasePendingDeliveryStorage,
    recipient: &BareJid,
    session: &SmSessionId,
    expected: &[&str],
) {
    for limit in [1, 2, expected.len()] {
        assert!(storage
            .claim_archive_ordered_batch_for_session(
                recipient,
                session,
                &PendingClaimToken::fresh(),
                0
            )
            .await
            .expect("claim zero-sized archive-ordered batch")
            .is_empty());
        let mut claimed = Vec::new();
        loop {
            let batch = storage
                .claim_archive_ordered_batch_for_session(
                    recipient,
                    session,
                    &PendingClaimToken::fresh(),
                    limit,
                )
                .await
                .expect("claim archive-ordered pending batch");
            assert!(batch.len() <= limit);
            if batch.is_empty() {
                break;
            }
            for (index, row) in batch.iter().enumerate() {
                storage
                    .record_pushed_at(&row.id, (claimed.len() + index + 1) as u32)
                    .await
                    .expect("writer sequences claimed batch");
            }
            claimed.extend(batch.into_iter().map(|row| row.id.as_str().to_owned()));
            assert!(
                claimed.len() <= expected.len(),
                "claimed rows cannot repeat"
            );
        }
        assert_eq!(
            claimed, expected,
            "mixed order must not depend on batch size"
        );
        storage
            .release_claim(session)
            .await
            .expect("release pending delivery claims");
    }
}

struct FixedPendingDispatch(PendingDispatchReadiness);

#[async_trait]
impl PendingDispatchGate for FixedPendingDispatch {
    async fn check_turn(
        &self,
        _row: &PendingRow,
        _resource: &FullJid,
        _stream: Option<&SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        Ok(self.0)
    }
}

struct PendingAckDispatchGate {
    storage: Arc<dyn PendingDeliveryStorage>,
    deferred: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl PendingDispatchGate for PendingAckDispatchGate {
    async fn check_turn(
        &self,
        row: &PendingRow,
        _resource: &FullJid,
        _stream: Option<&SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        if row.id.as_str() == "a-earlier-pending-id"
            && self
                .storage
                .list(&row.recipient)
                .await?
                .iter()
                .any(|pending| pending.id.as_str() == "z-later-pending-id")
        {
            self.deferred.notify_one();
            return Ok(PendingDispatchReadiness::Deferred);
        }
        Ok(PendingDispatchReadiness::Ready)
    }
}

async fn ordered_pending_resolver() -> MamArchiveResolver {
    let mam = InMemoryMamStorage::new();
    for id in ["first", "second"] {
        seed_archived_message(
            &mam,
            "alice@example.com",
            id,
            Some(valid_archived_stanza_xml("alice@example.com", id)),
        )
        .await;
    }
    MamArchiveResolver {
        mam_storage: Arc::new(mam),
    }
}

struct OrderingReleaseFails {
    inner: DatabasePendingDeliveryStorage,
    attempts: std::sync::atomic::AtomicUsize,
    failed: tokio::sync::Notify,
    ambiguous_release: Option<Arc<tokio::sync::Notify>>,
    release_blocked: std::sync::atomic::AtomicBool,
    offer_fault: Option<Arc<OfferFault>>,
    delete_fault: Option<Arc<DeleteFault>>,
}

struct DeleteFault {
    blocked: std::sync::atomic::AtomicBool,
    failed: tokio::sync::Notify,
}

struct OfferFault {
    first: std::sync::atomic::AtomicBool,
    blocked: std::sync::atomic::AtomicBool,
}

struct WakeWhenDispatchStarts(tokio::sync::Notify);

#[async_trait]
impl PendingDispatchGate for WakeWhenDispatchStarts {
    async fn check_turn(
        &self,
        _row: &PendingRow,
        _resource: &FullJid,
        _stream: Option<&SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        self.0.notify_one();
        Ok(PendingDispatchReadiness::Ready)
    }
}

#[async_trait]
impl PendingDeliveryStorage for OrderingReleaseFails {
    async fn notification_recovery_high_water(
        &self,
    ) -> Result<
        Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
        waddle_xmpp::pending_delivery::storage::PendingStorageError,
    > {
        self.inner.notification_recovery_high_water().await
    }

    async fn list_unoutboxed_archived_after(
        &self,
        after: Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
        through: Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
        limit: usize,
    ) -> Result<
        Vec<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryRow>,
        waddle_xmpp::pending_delivery::storage::PendingStorageError,
    > {
        self.inner
            .list_unoutboxed_archived_after(after, through, limit)
            .await
    }

    fn notification_custody_mode(
        &self,
    ) -> waddle_xmpp::pending_delivery::storage::PendingNotificationCustodyMode {
        self.inner.notification_custody_mode()
    }

    async fn mark_notification_outboxed(
        &self,
        id: &waddle_xmpp::pending_delivery::PendingRowId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.mark_notification_outboxed(id).await
    }

    fn quota_policy(&self) -> waddle_xmpp::pending_delivery::QuotaPolicy {
        self.inner.quota_policy()
    }

    async fn insert(&self, row: PendingRow) -> Result<InsertOutcome, PendingStorageError> {
        self.inner.insert(row).await
    }
    async fn list(&self, recipient: &BareJid) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner.list(recipient).await
    }
    async fn claim_for_session(
        &self,
        recipient: &BareJid,
        session: &waddle_xmpp::pending_delivery::SmSessionId,
    ) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner.claim_for_session(recipient, session).await
    }
    async fn claim_batch_for_session(
        &self,
        recipient: &BareJid,
        session: &waddle_xmpp::pending_delivery::SmSessionId,
        after: Option<&PendingRowId>,
        limit: usize,
    ) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner
            .claim_batch_for_session(recipient, session, after, limit)
            .await
    }
    async fn claim_archive_ordered_batch_for_session(
        &self,
        recipient: &BareJid,
        session: &SmSessionId,
        token: &PendingClaimToken,
        limit: usize,
    ) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner
            .claim_archive_ordered_batch_for_session(recipient, session, token, limit)
            .await
    }
    async fn release_unpushed_row_if_session(
        &self,
        id: &PendingRowId,
        session: &SmSessionId,
        token: &PendingClaimToken,
    ) -> Result<u64, PendingStorageError> {
        let attempt = self
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .release_blocked
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.failed.notify_one();
            return Err(PendingStorageError::Other(
                "release backend still unavailable".into(),
            ));
        }
        if attempt < 2 {
            if let Some(resume) = &self.ambiguous_release {
                self.inner
                    .release_unpushed_row_if_session(id, session, token)
                    .await?;
                self.failed.notify_one();
                if attempt == 0 {
                    resume.notified().await;
                }
            } else {
                self.failed.notify_one();
            }
            return Err(PendingStorageError::Other(
                "injected release failure".into(),
            ));
        }
        self.inner
            .release_unpushed_row_if_session(id, session, token)
            .await
    }
    async fn mark_claim_offered(
        &self,
        claim: &waddle_xmpp::pending_delivery::storage::PendingClaim,
    ) -> Result<bool, PendingStorageError> {
        if let Some(fault) = &self.offer_fault {
            if fault.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                assert!(self.inner.mark_claim_offered(claim).await?);
                return Err(PendingStorageError::Other(
                    "offer committed but response lost".into(),
                ));
            }
            if fault.blocked.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(PendingStorageError::Other(
                    "offer reconciliation still unavailable".into(),
                ));
            }
        }
        self.inner.mark_claim_offered(claim).await
    }
    async fn release_unqueued_offer(
        &self,
        claim: &waddle_xmpp::pending_delivery::storage::PendingClaim,
    ) -> Result<u64, PendingStorageError> {
        self.inner.release_unqueued_offer(claim).await
    }
    async fn list_unoffered_claims(
        &self,
        recipient: &BareJid,
        after: Option<&PendingRowId>,
        before: i64,
        limit: usize,
    ) -> Result<Vec<waddle_xmpp::pending_delivery::storage::PendingClaim>, PendingStorageError>
    {
        self.inner
            .list_unoffered_claims(recipient, after, before, limit)
            .await
    }
    async fn delete_claimed(
        &self,
        session: &waddle_xmpp::pending_delivery::SmSessionId,
    ) -> Result<u64, PendingStorageError> {
        self.inner.delete_claimed(session).await
    }
    async fn delete_row(&self, id: &PendingRowId) -> Result<u64, PendingStorageError> {
        self.inner.delete_row(id).await
    }
    async fn delete_unsequenced_claim(
        &self,
        claim: &waddle_xmpp::pending_delivery::storage::PendingClaim,
        phase: waddle_xmpp::pending_delivery::storage::PendingClaimPhase,
    ) -> Result<u64, PendingStorageError> {
        if let Some(fault) = &self.delete_fault {
            if fault.blocked.load(std::sync::atomic::Ordering::SeqCst) {
                fault.failed.notify_one();
                return Err(PendingStorageError::Other(
                    "guarded deletion still unavailable".into(),
                ));
            }
        }
        self.inner.delete_unsequenced_claim(claim, phase).await
    }
    async fn release_claim(
        &self,
        session: &waddle_xmpp::pending_delivery::SmSessionId,
    ) -> Result<u64, PendingStorageError> {
        self.inner.release_claim(session).await
    }
    async fn release_row(&self, id: &PendingRowId) -> Result<u64, PendingStorageError> {
        self.inner.release_row(id).await
    }
    async fn record_pushed_at(
        &self,
        id: &PendingRowId,
        sequence: u32,
    ) -> Result<u64, PendingStorageError> {
        self.inner.record_pushed_at(id, sequence).await
    }
    async fn delete_acked_in_window(
        &self,
        session: &waddle_xmpp::pending_delivery::SmSessionId,
        from_exclusive: u32,
        to_inclusive: u32,
        authority: waddle_xmpp::pending_delivery::storage::PendingAckAuthority<'_>,
    ) -> Result<u64, PendingStorageError> {
        self.inner
            .delete_acked_in_window(session, from_exclusive, to_inclusive, authority)
            .await
    }
    async fn list_orphaned_claims(
        &self,
        live: &[waddle_xmpp::pending_delivery::SmSessionId],
        claimed_before_ms: i64,
    ) -> Result<Vec<(PendingRowId, waddle_xmpp::pending_delivery::SmSessionId)>, PendingStorageError>
    {
        self.inner
            .list_orphaned_claims(live, claimed_before_ms)
            .await
    }
    async fn count(&self, recipient: &BareJid) -> Result<u32, PendingStorageError> {
        self.inner.count(recipient).await
    }
    async fn delete_older_than(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, PendingStorageError> {
        self.inner.delete_older_than(cutoff).await
    }
    async fn scrub_for_tombstone(
        &self,
        target: &waddle_xmpp::tombstone::TombstoneTarget,
    ) -> Result<u64, PendingStorageError> {
        self.inner.scrub_for_tombstone(target).await
    }
}

struct NotifyDeferredPendingGate(Arc<tokio::sync::Notify>);

#[async_trait]
impl PendingDispatchGate for NotifyDeferredPendingGate {
    async fn check_turn(
        &self,
        _row: &PendingRow,
        _resource: &FullJid,
        _stream: Option<&SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        self.0.notify_one();
        Ok(PendingDispatchReadiness::Deferred)
    }
}

#[tokio::test]
async fn transient_only_fake_supports_ordered_claims_but_archived_rows_fail_closed() {
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    let recipient = bare("alice@example.com");
    let session = SmSessionId::new("transient-ordered");
    storage
        .insert(transient_row("alice@example.com", "transient"))
        .await
        .expect("insert transient pending row");
    assert_eq!(
        storage
            .claim_archive_ordered_batch_for_session(
                &recipient,
                &session,
                &PendingClaimToken::fresh(),
                8
            )
            .await
            .expect("claim archive-ordered pending batch")
            .len(),
        1
    );
    storage
        .insert(archived_row("alice@example.com", "archive-1"))
        .await
        .expect("insert archived pending row");
    assert!(matches!(
        storage
            .claim_archive_ordered_batch_for_session(
                &recipient,
                &session,
                &PendingClaimToken::fresh(),
                8
            )
            .await,
        Err(PendingStorageError::ArchiveOrderingUnsupported)
    ));
    assert!(storage
        .list(&recipient)
        .await
        .expect("list pending delivery rows")
        .iter()
        .find(|row| row.payload.is_archived())
        .expect("archived pending row remains stored")
        .flushed_in_session
        .is_none());
}

#[tokio::test]
async fn pending_row_deleted_only_after_sm_ack() {
    // Q7b end-to-end (issue #209 PR #347):
    // 1. Insert a transient row.
    // 2. Flush to a registered resource — row is claimed + pushed
    //    (OutboundStanza in the channel) but stays in storage.
    // 3. Simulate the recipient main loop's `record_pushed_at`
    //    after `record_outbound`.
    // 4. Simulate an SM `<a h>` ack via `delete_acked_in_window`.
    // 5. Verify the row is now gone.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "hi"))
        .await
        .unwrap();

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);

    let session_id = waddle_xmpp::pending_delivery::SmSessionId::new("sm-stream-uuid-7");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&session_id),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.pushed, 1);
    // Row stays in storage post-flush, claimed by this session.
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);
    let pushed = rx.try_recv().expect("flush stanza pushed to channel");
    let row_id = pushed
        .pending_row_id
        .clone()
        .expect("flush stanza carries source row id");

    // Recipient main loop simulation: after `record_outbound`
    // assigns SM outbound counter (say h=7), bind it to the row.
    storage.record_pushed_at(&row_id, 7).await.unwrap();

    // Pre-ack: row is still there.
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);

    // Pre-ack with h=6 (covers earlier stanzas, not this one).
    let removed = storage
        .delete_acked_in_window(
            &session_id,
            0,
            6,
            waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable,
        )
        .await
        .unwrap();
    assert_eq!(removed, 0, "ack(h=6) does not cover h=7 row");
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);

    // SM ack arrives covering h=7.
    let removed = storage
        .delete_acked_in_window(
            &session_id,
            6,
            7,
            waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable,
        )
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(
        storage.count(&bare("alice@example.com")).await.unwrap(),
        0,
        "row deleted only after SM-ack (locked Q7b)"
    );
}

#[tokio::test]
async fn pending_row_released_on_pre_ack_session_death() {
    // Q7c end-to-end (issue #209 PR #347):
    // 1. Insert a row + flush via session-A.
    // 2. Stamp it with outbound_sequence (push happened).
    // 3. Session-A dies BEFORE the recipient's SM `<a h>` ack
    //    arrives (e.g. socket dropped). `release_claim(session_A)`
    //    is called by the SM janitor / shutdown drain.
    // 4. A second resource (session-B) recovers and re-claims —
    //    the released row must be eligible.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "hi"))
        .await
        .unwrap();

    let registry = ConnectionRegistry::new();
    let resource_a = full("alice@example.com/laptop");
    let (tx_a, mut rx_a) = tokio::sync::mpsc::channel(8);
    registry.register(resource_a.clone(), tx_a);

    let session_a = waddle_xmpp::pending_delivery::SmSessionId::new("sm-stream-laptop-uuid");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource_a,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&session_a),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.pushed, 1);
    let pushed = rx_a.try_recv().expect("flush stanza pushed");
    let row_id = pushed.pending_row_id.clone().unwrap();
    // Recipient stamped sequence, but no SM-ack arrives.
    storage.record_pushed_at(&row_id, 3).await.unwrap();

    // Session-A dies pre-ack — the SM janitor's release_claim
    // restores the row to the unclaimed pool.
    let released = storage.release_claim(&session_a).await.unwrap();
    assert_eq!(released, 1);

    // Verify release_claim cleared outbound_sequence too — a
    // stale value would let session-B's first ack delete the row
    // before it even pushes (Qodo review on PR #358).
    let after_release = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(after_release.len(), 1);
    assert!(after_release[0].outbound_sequence.is_none());
    assert!(after_release[0].flushed_in_session.is_none());

    // Second resource comes online and claims for itself with a
    // distinct SM session id (different XEP-0198 stream).
    let resource_b = full("alice@example.com/web");
    let (tx_b, mut rx_b) = tokio::sync::mpsc::channel(8);
    registry.register(resource_b.clone(), tx_b);
    let session_b = waddle_xmpp::pending_delivery::SmSessionId::new("sm-stream-web-uuid");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource_b,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&session_b),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.pushed, 1, "row re-flushed to recovering resource-B");
    let pushed_b = rx_b.try_recv().expect("flush stanza pushed to resource-B");
    assert_eq!(pushed_b.pending_row_id.unwrap(), row_id, "same row");
}

#[tokio::test]
async fn ack_before_record_pushed_at_skips_unsequenced_row() {
    // Greptile review on PR #358: documents the storage-layer
    // contract that motivates the `record_pushed_at` /
    // `delete_acked_in_window` ordering rule in the websocket main
    // loop. If `delete_acked_in_window` runs while a freshly-claimed
    // row's `outbound_sequence` is still NULL, the row is skipped
    // (correct: NULL means "not yet pushed, no h-coverage
    // possible"). The websocket main loop guarantees the
    // record_pushed_at completes before the next inbound frame
    // (including the SM ack) is processed by awaiting it inline
    // — this test pins down the storage semantics so a future
    // refactor that re-introduces async stamping breaks visibly.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "hi"))
        .await
        .unwrap();
    let session = waddle_xmpp::pending_delivery::SmSessionId::new("sm-stream");
    let claimed = storage
        .claim_for_session(&bare("alice@example.com"), &session)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let row_id = claimed[0].id.clone();
    // Ack runs before record_pushed_at — outbound_sequence is
    // NULL so the row is skipped. This is the failure mode
    // Greptile flagged when both calls were spawned: the row
    // would persist claimed-but-never-acked until session death.
    let removed = storage
        .delete_acked_in_window(
            &session,
            0,
            100,
            waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable,
        )
        .await
        .unwrap();
    assert_eq!(
        removed, 0,
        "NULL outbound_sequence is skipped by delete_acked_in_window"
    );
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);

    // Now record_pushed_at fires (inline ordering would have done
    // this BEFORE the ack). A subsequent ack covering the same
    // h DOES delete the row. This proves recovery — the next ack
    // after the stamp completes the cleanup.
    storage.record_pushed_at(&row_id, 50).await.unwrap();
    let removed = storage
        .delete_acked_in_window(
            &session,
            0,
            50,
            waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable,
        )
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 0);
}

#[tokio::test]
async fn list_orphaned_claims_returns_only_dead_session_rows() {
    // Issue #209 PR #360 storage-layer contract test for the
    // claim-expiry janitor. Three rows: row-A claimed by
    // session-live, row-B claimed by session-dead, row-C
    // unclaimed. With live=[session-live], the janitor should see
    // only row-B in the orphan list. row-A is recoverable, row-C
    // doesn't need recovery.
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    let alice = bare("alice@example.com");
    for body in ["a", "b", "c"] {
        storage
            .insert(transient_row("alice@example.com", body))
            .await
            .unwrap();
    }
    let session_live = SmSessionId::new("sm-stream-live");
    let session_dead = SmSessionId::new("sm-stream-dead");
    // Claim two rows under each session in turn (claim_for_session
    // takes whatever's currently unclaimed, so call sequentially).
    let claimed_live = storage
        .claim_for_session(&alice, &session_live)
        .await
        .unwrap();
    assert_eq!(claimed_live.len(), 3);
    // Release one row back to unclaimed (simulating partial-success);
    // then "transfer" one to session_dead by releasing all and
    // re-claiming individually.
    for row in &claimed_live {
        storage.release_row(&row.id).await.unwrap();
    }
    // Now manually claim row[0] under session_live, row[1] under
    // session_dead, leave row[2] unclaimed.
    // claim_for_session is all-or-nothing, so build the state via
    // direct inserts on a fresh storage.
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    for (body, session_opt) in [
        ("a", Some(&session_live)),
        ("b", Some(&session_dead)),
        ("c", None),
    ] {
        let mut row = transient_row("alice@example.com", body);
        row.flushed_in_session = session_opt.cloned();
        storage.insert(row).await.unwrap();
    }
    // Janitor sequence: adopt unstamped claims (these rows were
    // inserted with the claim pre-set, so no stamp exists), then list.
    storage
        .stamp_unstamped_claims(chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    let orphans = storage
        .list_orphaned_claims(std::slice::from_ref(&session_live), i64::MAX)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1, "only the dead-session row is orphaned");
    assert_eq!(
        orphans[0].1, session_dead,
        "orphan tagged with dead session"
    );
    // Releasing the orphan via `release_row` clears the claim.
    storage.release_row(&orphans[0].0).await.unwrap();
    let after = storage
        .list_orphaned_claims(std::slice::from_ref(&session_live), i64::MAX)
        .await
        .unwrap();
    assert!(after.is_empty(), "no orphans after release");
    // The live-session and unclaimed rows remain in storage.
    assert_eq!(storage.count(&alice).await.unwrap(), 3);
}

#[tokio::test]
async fn list_orphaned_claims_with_empty_live_set_returns_all_claims() {
    // Startup recovery scenario (issue #209 PR #360): SM registry
    // is empty after a restart, every claim is orphaned. The
    // janitor releases them all so the recovering resources can
    // re-flush.
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    for body in ["a", "b"] {
        let mut row = transient_row("alice@example.com", body);
        row.flushed_in_session = Some(SmSessionId::new("sm-stream-pre-restart"));
        storage.insert(row).await.unwrap();
    }
    storage
        .stamp_unstamped_claims(chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    let orphans = storage.list_orphaned_claims(&[], i64::MAX).await.unwrap();
    assert_eq!(orphans.len(), 2);
}

// #1124 mixed-version guard (Greptile review): a claim with NO
// recency stamp — written by a pre-#1124 binary during a rolling
// deploy — means "recency unknown" and must NOT be release-eligible
// until the janitor adopts it, even with an empty live-set and a
// wide-open floor. Otherwise the mid-flight release re-opens exactly
// during the deploy window.
#[tokio::test]
async fn unstamped_claim_is_skipped_until_adopted() {
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    let mut row = transient_row("alice@example.com", "legacy-claimed");
    row.flushed_in_session = Some(SmSessionId::new("transient:web:legacy"));
    storage.insert(row).await.unwrap();

    let orphans = storage.list_orphaned_claims(&[], i64::MAX).await.unwrap();
    assert!(
        orphans.is_empty(),
        "an unstamped claim must be invisible until adopted"
    );

    let adopted = storage
        .stamp_unstamped_claims(chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    assert_eq!(adopted, 1);
    // Adoption starts the floor clock: still fresh under the
    // production floor, eligible once aged past it.
    let floor_in_past = chrono::Utc::now().timestamp_millis() - 180_000;
    assert!(storage
        .list_orphaned_claims(&[], floor_in_past)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        storage
            .list_orphaned_claims(&[], i64::MAX)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn flush_drops_pending_row_when_sender_blocked_after_intake() {
    // Locked XEP-0191 §2 step 4 (issue #209 PR #360): if the
    // recipient blocks the sender AFTER the row was queued, the
    // flush MUST drop the row instead of replaying it. The block
    // is final until lifted, so the row is `delete_row`'d (not
    // released) — no retry needed.
    use waddle_xmpp::xep::xep0191::{BlockingStorage, InMemoryBlockingStorage};
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "blocked-after-intake"))
        .await
        .unwrap();
    // Recipient blocks the sender BEFORE flush.
    let blocking = InMemoryBlockingStorage::new();
    blocking.set_blocklist(bare("alice@example.com"), vec![bare("bob@elsewhere")]);
    let blocking_arc: Arc<dyn BlockingStorage> = Arc::new(blocking);
    // Wire a recovering session.
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-block-test");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: Some(&blocking_arc),
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.claimed, 1);
    assert_eq!(outcome.pushed, 0, "blocked sender's row not pushed");
    assert_eq!(outcome.dropped_blocked, 1);
    // Row is deleted from storage (block is final until lifted).
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 0);
    // Nothing was sent on the wire.
    assert!(
        rx.try_recv().is_err(),
        "no flush stanza pushed for blocked sender"
    );
}

#[tokio::test]
async fn flush_aborts_on_blocking_storage_failure_fail_closed() {
    // Fail-closed semantic (mirrors interpret.rs intake-pass policy):
    // if blocking-storage errors at flush time, the flush MUST abort
    // rather than degrade to an empty blocklist (which would silently
    // let blocked senders through to MAM/inbox via re-delivery).
    use async_trait::async_trait;
    use waddle_xmpp::xep::xep0191::{BlockingStorage, BlockingStorageError};
    #[derive(Debug, thiserror::Error)]
    #[error("simulated backend down")]
    struct SimulatedFailure;
    struct FailingBlocking;
    #[async_trait]
    impl BlockingStorage for FailingBlocking {
        async fn list_blocked_jids(
            &self,
            _user: &BareJid,
        ) -> Result<Vec<BareJid>, BlockingStorageError> {
            Err(BlockingStorageError::new(SimulatedFailure))
        }
    }
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "must-not-leak"))
        .await
        .unwrap();
    let blocking_arc: Arc<dyn BlockingStorage> = Arc::new(FailingBlocking);
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-fail-closed");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: Some(&blocking_arc),
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    // Fail-closed: nothing claimed, nothing pushed, row stays for retry.
    assert_eq!(outcome.claimed, 0);
    assert_eq!(outcome.pushed, 0);
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);
}

#[tokio::test]
async fn release_row_if_session_skips_when_a_fresh_claim_replaced_the_dead_session() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    let alice = bare("alice@example.com");
    storage
        .insert(transient_row("alice@example.com", "wedge-target"))
        .await
        .unwrap();

    let dead_session = SmSessionId::new("sm-stream-dead");
    let live_session = SmSessionId::new("sm-stream-fresh-bind");
    let claimed = storage
        .claim_for_session(&alice, &dead_session)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    let row_id = claimed[0].id.clone();
    storage.record_pushed_at(&row_id, 7).await.unwrap();

    storage.release_claim(&dead_session).await.unwrap();
    let reclaimed = storage
        .claim_for_session(&alice, &live_session)
        .await
        .unwrap();
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].id, row_id);
    storage.record_pushed_at(&row_id, 11).await.unwrap();

    let result = storage
        .release_row_if_session(&row_id, &dead_session)
        .await
        .unwrap();
    assert_eq!(result, 0);

    let after = storage.list(&alice).await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].flushed_in_session.as_ref(), Some(&live_session));
    assert_eq!(after[0].outbound_sequence, Some(11));
}

#[tokio::test]
async fn release_row_if_session_releases_when_claim_unchanged() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    let alice = bare("alice@example.com");
    storage
        .insert(transient_row("alice@example.com", "still-dead"))
        .await
        .unwrap();
    let dead_session = SmSessionId::new("sm-stream-dead");
    let claimed = storage
        .claim_for_session(&alice, &dead_session)
        .await
        .unwrap();
    let row_id = claimed[0].id.clone();
    storage.record_pushed_at(&row_id, 3).await.unwrap();

    let result = storage
        .release_row_if_session(&row_id, &dead_session)
        .await
        .unwrap();
    assert_eq!(result, 1);

    let after = storage.list(&alice).await.unwrap();
    assert!(after[0].flushed_in_session.is_none());
    assert!(after[0].outbound_sequence.is_none());
}

#[tokio::test]
async fn list_orphaned_claims_excludes_active_session_rows() {
    // Codex/Qodo P1 review on PR #360: the claim-expiry janitor's
    // "live" set MUST include both detached/resumable SM sessions
    // (`sm_session_registry.live_session_ids()`) AND currently-
    // connected active SM sessions (`ConnectionEntry.sm_stream_id`).
    // Without the active half, a row claimed by a connected
    // resource awaiting `<a h>` would be misclassified as orphaned
    // and `release_row`'d, breaking the SM-ack lifecycle and
    // producing a duplicate flush on the next presence transition.
    //
    // This test pins the storage-layer contract: passing the
    // active session id into `list_orphaned_claims`'s `live`
    // argument MUST exclude its rows from the orphan list. The
    // janitor wiring in `start_with_config` builds the union and
    // is exercised by integration coverage above.
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    let mut row = transient_row("alice@example.com", "active");
    let active_session = SmSessionId::new("sm-stream-active");
    row.flushed_in_session = Some(active_session.clone());
    storage.insert(row).await.unwrap();

    // Sweep with active_session in the live set: NOT an orphan.
    storage
        .stamp_unstamped_claims(chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    let orphans = storage
        .list_orphaned_claims(std::slice::from_ref(&active_session), i64::MAX)
        .await
        .unwrap();
    assert!(
        orphans.is_empty(),
        "row claimed by an active SM session must not be flagged as orphaned"
    );

    // Sweep with active session MISSING from the live set: now an
    // orphan. This is the failure mode that prompted the fix —
    // the previous janitor only consulted the detached registry,
    // which would have produced this incorrect result.
    let dead_session = SmSessionId::new("sm-stream-something-else");
    let orphans = storage
        .list_orphaned_claims(std::slice::from_ref(&dead_session), i64::MAX)
        .await
        .unwrap();
    assert_eq!(
        orphans.len(),
        1,
        "row IS an orphan when its session is missing from the live set"
    );
    assert_eq!(orphans[0].1, active_session);
}

#[tokio::test]
async fn janitor_releases_rows_with_dead_sessions() {
    // End-to-end exercise of the claim-expiry janitor's data flow
    // (issue #209 PR #360): given a mixture of rows tagged with
    // a live session, a dead session, and an unclaimed row, the
    // janitor's expected sequence (`list_orphaned_claims(live)`
    // → `release_row(orphan)`) MUST release exactly the dead-
    // session rows and leave the live + unclaimed rows alone.
    //
    // The janitor task itself runs in the websocket runtime and
    // is not directly addressable from a unit test; this test
    // pins the storage-layer flow that the janitor relies on.
    // The websocket wiring (live-set union of detached +
    // active SM streams) is verified separately by
    // `list_orphaned_claims_excludes_active_session_rows`.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    let alice = bare("alice@example.com");

    // Build the state directly (claim_for_session is all-or-nothing,
    // which doesn't fit the test setup of mixed claim states).
    let live_session = SmSessionId::new("sm-stream-live");
    let dead_session_a = SmSessionId::new("sm-stream-dead-a");
    let dead_session_b = SmSessionId::new("sm-stream-dead-b");
    for (body, session_opt, sequence_opt) in [
        ("live-claimed", Some(live_session.clone()), Some(7u32)),
        ("dead-claimed-a", Some(dead_session_a.clone()), Some(3u32)),
        ("dead-claimed-b-no-seq", Some(dead_session_b.clone()), None),
        ("unclaimed", None, None),
    ] {
        let mut row = transient_row("alice@example.com", body);
        row.flushed_in_session = session_opt;
        row.outbound_sequence = sequence_opt;
        storage.insert(row).await.unwrap();
    }
    assert_eq!(storage.count(&alice).await.unwrap(), 4);

    // Janitor sweep step 1: adopt unstamped claims, then ask for
    // orphans given the live set.
    storage
        .stamp_unstamped_claims(chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    let orphans = storage
        .list_orphaned_claims(std::slice::from_ref(&live_session), i64::MAX)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 2, "two dead-session rows are orphaned");
    let orphan_sessions: std::collections::HashSet<_> =
        orphans.iter().map(|(_, s)| s.clone()).collect();
    assert!(orphan_sessions.contains(&dead_session_a));
    assert!(orphan_sessions.contains(&dead_session_b));

    // Janitor sweep step 2: release each orphan row.
    for (row_id, _) in &orphans {
        storage.release_row(row_id).await.unwrap();
    }

    // Post-sweep assertions:
    // - Live row stays tagged + sequenced (will be deleted by SM ack).
    // - Both dead-session rows are now unclaimed (re-flush eligible).
    // - The originally-unclaimed row is untouched.
    // - No rows were deleted — the janitor only releases.
    assert_eq!(storage.count(&alice).await.unwrap(), 4, "no rows deleted");
    let after = storage.list(&alice).await.unwrap();
    let by_body: std::collections::HashMap<&str, &PendingRow> = after
        .iter()
        .map(|row| {
            let body_marker = match &row.payload {
                PendingPayload::Transient(m) => m.bodies.get("").map(|b| b.as_str()).unwrap_or(""),
                _ => "",
            };
            (body_marker, row)
        })
        .collect();
    let live_row = by_body.get("live-claimed").expect("live row present");
    assert_eq!(live_row.flushed_in_session.as_ref(), Some(&live_session));
    assert_eq!(live_row.outbound_sequence, Some(7));
    let dead_a = by_body.get("dead-claimed-a").expect("dead-a present");
    assert!(dead_a.flushed_in_session.is_none(), "released by janitor");
    assert!(
        dead_a.outbound_sequence.is_none(),
        "release_row clears outbound_sequence"
    );
    let dead_b = by_body
        .get("dead-claimed-b-no-seq")
        .expect("dead-b present");
    assert!(dead_b.flushed_in_session.is_none());
    let unclaimed = by_body.get("unclaimed").expect("unclaimed present");
    assert!(unclaimed.flushed_in_session.is_none());
}

// #1124: an in-flight non-SM flush claims rows under a synthetic
// `transient:` session id that is never in the janitor's live-set.
// The claim recency floor must keep the janitor's hands off those
// claims while the flush is running, and still release them once
// they age past the floor (post-crash orphan recovery).
#[tokio::test]
async fn janitor_floor_protects_in_flight_transient_claims() {
    let storage = InMemoryPendingDeliveryStorage::unlimited();
    let alice = bare("alice@example.com");
    for body in ["a", "b"] {
        storage
            .insert(transient_row("alice@example.com", body))
            .await
            .unwrap();
    }
    let transient_session = SmSessionId::new("transient:web-resource:0197fe2a");
    let claimed = storage
        .claim_batch_for_session(&alice, &transient_session, None, 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 2);

    // Janitor pass with a floor 3 intervals in the past (the
    // production shape): the just-claimed rows are fresh → skipped,
    // even though `transient:` is not in the (empty) live-set.
    let floor_in_past = chrono::Utc::now().timestamp_millis() - 180_000;
    let orphans = storage
        .list_orphaned_claims(&[], floor_in_past)
        .await
        .unwrap();
    assert!(
        orphans.is_empty(),
        "#1124: an overlapping janitor pass must not release in-flight transient claims"
    );

    // Once the claim ages past the floor (post-crash scenario,
    // simulated with a floor in the future), it is release-eligible.
    let orphans = storage.list_orphaned_claims(&[], i64::MAX).await.unwrap();
    assert_eq!(
        orphans.len(),
        2,
        "genuinely orphaned claims must still be released after the floor"
    );
}

// #1124 DB-backend mirror of the floor contract, including the
// release path clearing the recency stamp so a released-then-
// re-claimed row gets a fresh stamp.

// #1124 mixed-version guard, DB backend: a claim row written by a
// pre-#1124 binary (flushed_in_session set, claimed_at_ms NULL) must
// be invisible to the janitor until adopted, then age normally.

#[tokio::test]
async fn flush_blocked_row_releases_claim_when_delete_fails() {
    // Copilot review on PR #360: if `delete_row` fails for a
    // blocked row, the row would otherwise stay tagged with the
    // current (still-live) SM session id. The SM-expiry janitor
    // wouldn't see it as orphaned, the SM ack wouldn't delete it
    // (NULL outbound_sequence), and the next flush wouldn't
    // re-claim it. Permanent wedge + quota leak. Fix: fall back
    // to `release_row` so the next flush can re-check the block.
    use async_trait::async_trait;
    use waddle_xmpp::pending_delivery::storage::PendingStorageError;
    use waddle_xmpp::xep::xep0191::{BlockingStorage, InMemoryBlockingStorage};

    // Wrap an in-memory storage so `delete_row` fails once but
    // every other operation passes through.
    struct DeleteRowFails {
        inner: InMemoryPendingDeliveryStorage,
    }
    #[async_trait]
    impl PendingDeliveryStorage for DeleteRowFails {
        async fn notification_recovery_high_water(
            &self,
        ) -> Result<
            Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
            waddle_xmpp::pending_delivery::storage::PendingStorageError,
        > {
            self.inner.notification_recovery_high_water().await
        }

        async fn list_unoutboxed_archived_after(
            &self,
            after: Option<
                waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal,
            >,
            through: Option<
                waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal,
            >,
            limit: usize,
        ) -> Result<
            Vec<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryRow>,
            waddle_xmpp::pending_delivery::storage::PendingStorageError,
        > {
            self.inner
                .list_unoutboxed_archived_after(after, through, limit)
                .await
        }

        fn notification_custody_mode(
            &self,
        ) -> waddle_xmpp::pending_delivery::storage::PendingNotificationCustodyMode {
            self.inner.notification_custody_mode()
        }

        async fn mark_notification_outboxed(
            &self,
            id: &waddle_xmpp::pending_delivery::PendingRowId,
        ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
            self.inner.mark_notification_outboxed(id).await
        }

        fn quota_policy(&self) -> waddle_xmpp::pending_delivery::QuotaPolicy {
            self.inner.quota_policy()
        }

        async fn insert(&self, row: PendingRow) -> Result<InsertOutcome, PendingStorageError> {
            self.inner.insert(row).await
        }
        async fn list(&self, recipient: &BareJid) -> Result<Vec<PendingRow>, PendingStorageError> {
            self.inner.list(recipient).await
        }
        async fn claim_for_session(
            &self,
            recipient: &BareJid,
            session: &waddle_xmpp::pending_delivery::SmSessionId,
        ) -> Result<Vec<PendingRow>, PendingStorageError> {
            self.inner.claim_for_session(recipient, session).await
        }
        async fn claim_batch_for_session(
            &self,
            recipient: &BareJid,
            session: &waddle_xmpp::pending_delivery::SmSessionId,
            after: Option<&PendingRowId>,
            limit: usize,
        ) -> Result<Vec<PendingRow>, PendingStorageError> {
            self.inner
                .claim_batch_for_session(recipient, session, after, limit)
                .await
        }
        async fn delete_claimed(
            &self,
            session: &waddle_xmpp::pending_delivery::SmSessionId,
        ) -> Result<u64, PendingStorageError> {
            self.inner.delete_claimed(session).await
        }
        async fn delete_row(&self, _id: &PendingRowId) -> Result<u64, PendingStorageError> {
            Err(PendingStorageError::Other(
                "simulated delete failure".into(),
            ))
        }
        async fn release_claim(
            &self,
            session: &waddle_xmpp::pending_delivery::SmSessionId,
        ) -> Result<u64, PendingStorageError> {
            self.inner.release_claim(session).await
        }
        async fn release_row(&self, id: &PendingRowId) -> Result<u64, PendingStorageError> {
            self.inner.release_row(id).await
        }
        async fn record_pushed_at(
            &self,
            id: &PendingRowId,
            sequence: u32,
        ) -> Result<u64, PendingStorageError> {
            self.inner.record_pushed_at(id, sequence).await
        }
        async fn delete_acked_in_window(
            &self,
            session: &waddle_xmpp::pending_delivery::SmSessionId,
            from_exclusive: u32,
            to_inclusive: u32,
            authority: waddle_xmpp::pending_delivery::storage::PendingAckAuthority<'_>,
        ) -> Result<u64, PendingStorageError> {
            self.inner
                .delete_acked_in_window(session, from_exclusive, to_inclusive, authority)
                .await
        }
        async fn list_orphaned_claims(
            &self,
            live: &[waddle_xmpp::pending_delivery::SmSessionId],
            claimed_before_ms: i64,
        ) -> Result<
            Vec<(PendingRowId, waddle_xmpp::pending_delivery::SmSessionId)>,
            PendingStorageError,
        > {
            self.inner
                .list_orphaned_claims(live, claimed_before_ms)
                .await
        }
        async fn count(&self, recipient: &BareJid) -> Result<u32, PendingStorageError> {
            self.inner.count(recipient).await
        }
        async fn delete_older_than(
            &self,
            cutoff: chrono::DateTime<chrono::Utc>,
        ) -> Result<u64, PendingStorageError> {
            self.inner.delete_older_than(cutoff).await
        }
        async fn scrub_for_tombstone(
            &self,
            target: &waddle_xmpp::tombstone::TombstoneTarget,
        ) -> Result<u64, PendingStorageError> {
            self.inner.scrub_for_tombstone(target).await
        }
    }

    let storage: Arc<dyn PendingDeliveryStorage> = Arc::new(DeleteRowFails {
        inner: InMemoryPendingDeliveryStorage::unlimited(),
    });
    storage
        .insert(transient_row("alice@example.com", "blocked-row"))
        .await
        .unwrap();
    let blocking = InMemoryBlockingStorage::new();
    blocking.set_blocklist(bare("alice@example.com"), vec![bare("bob@elsewhere")]);
    let blocking_arc: Arc<dyn BlockingStorage> = Arc::new(blocking);
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-wedge-test");

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: Some(&blocking_arc),
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.dropped_blocked, 1);

    // Row stays in storage (delete_row failed), but the claim
    // MUST be cleared by the release_row fallback so a future
    // flush can re-evaluate the blocklist or push it.
    let rows = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].flushed_in_session.is_none(),
        "release_row fallback cleared the wedged claim"
    );
    assert!(rows[0].outbound_sequence.is_none());
}

#[tokio::test]
async fn xep0160_promoted_stanzas_carry_original_receipt_time_in_delay() {
    // Issue #209 PR #361 dedicated XEP-0160 test (Greptile +
    // Copilot + Qodo P1 review): the SM-promoted-then-replayed
    // path MUST carry the ORIGINAL pending_delivery row's
    // `original_receipt_at` all the way through to the eventual
    // XEP-0203 `<delay/>` stamp on the offline replay, even
    // when the stanza was flushed to a live SM session that
    // disconnected pre-ack and the SM session later expired
    // (Q6 promotion re-creates the pending row).
    //
    // Failure mode this guards against: stamping `Utc::now()`
    // anywhere along the path (flush time, drain time, expiry
    // time) would mean the recipient sees the wrong delivery
    // time on their reconnect.
    //
    // End-to-end flow exercised:
    //   1. Insert pending row with original_receipt_at = T1.
    //   2. flush_for_resource sends OutboundStanza carrying T1.
    //   3. Recipient's main loop records into SM unacked queue
    //      with T1 (via record_outbound_with_receipt_at).
    //   4. Convert SM state → DetachedSession (simulates
    //      disconnect + detach at T2 >> T1).
    //   5. promote_session_unacked re-creates a pending row.
    //   6. Verify the new row's original_receipt_at == T1.
    use waddle_xmpp::stream_management::{DetachedSessionSnapshot, StreamManagementState};
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    let registry = ConnectionRegistry::new();
    let alice_bare = bare("alice@example.com");
    let alice_jid = full("alice@example.com/laptop");

    // T1 = the original failed-delivery time (a year ago).
    let t1 = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_700_000_000_000)
        .expect("valid millis");
    let mut row = transient_row("alice@example.com", "missed-while-offline");
    row.original_receipt_at = t1;
    let row_id = row.id.clone();
    storage.insert(row).await.unwrap();

    // Wire alice's recovering resource as the recipient.
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(alice_jid.clone(), tx);

    // Step 2: flush_for_resource through the SM-enabled path.
    let sm_session_id = waddle_xmpp::pending_delivery::SmSessionId::new("sm-stream-receipt-e2e");
    let outcome = flush_for_resource(
        &storage,
        &registry,
        &alice_bare,
        &alice_jid,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session_id),
            blocking_storage: None,
            owner: None,
            archive_resolver: &NullArchiveResolver,
        },
    )
    .await;
    assert_eq!(outcome.pushed, 1);

    // Step 3: pluck the OutboundStanza from the channel — it
    // MUST carry T1 as original_receipt_at.
    let pushed = rx.try_recv().expect("flush stanza pushed");
    assert_eq!(
        pushed.pending_row_id.as_ref(),
        Some(&row_id),
        "OutboundStanza tagged with source row id"
    );
    assert_eq!(
        pushed.original_receipt_at,
        Some(t1),
        "OutboundStanza carries the source row's original_receipt_at"
    );

    // Step 4: simulate the recipient's main loop recording the
    // outbound stanza into its SM unacked queue WITH T1, then
    // converting state → DetachedSession (i.e. transport drops).
    let mut sm_state = StreamManagementState::new();
    sm_state.enable("sm-stream-receipt-e2e".to_string(), true, Some(300));
    let xml = match &pushed.stanza {
        waddle_xmpp::Stanza::Message(m) => {
            let element: xmpp_parsers::minidom::Element = m.clone().into();
            let mut buf = Vec::new();
            element.write_to(&mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        }
        _ => panic!("expected Message"),
    };
    let _ = sm_state.record_outbound_with_receipt_at(
        xml,
        t1,
        waddle_xmpp::telemetry::attributes::SmEvictionPath::DirectOutbound,
    );

    // Convert to detached session (simulates transport drop).
    let detached = sm_state
        .to_detached_session(DetachedSessionSnapshot {
            user_id: "alice".to_string(),
            jid: alice_jid.clone(),
            occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            carbons_enabled: false,
            roster_interested: false,
            blocklist_interested: false,
            presence_available: false,
            presence_show: None,
            presence_status: None,
            presence_priority: 0,
            presence_payloads: Vec::new(),
            pending_subscribes_flushed: false,
        })
        .expect("session resumable");

    // Verify the detached snapshot preserved T1.
    assert_eq!(detached.unacked_stanzas.len(), 1);
    assert_eq!(detached.unacked_stanzas[0].original_receipt_at, t1);

    // Clear the original pending row so we observe only the
    // promoted row (the original would have been deleted by
    // SM-ack in production; here we simulate).
    storage.delete_row(&row_id).await.unwrap();

    // Step 5: SM-expiry promotion re-creates the pending row.
    let user_registry = test_user_registry();
    let summary = crate::sm_promotion::promote_session_unacked(
        &detached,
        &registry,
        &user_registry,
        &storage,
        &waddle_xmpp::protocol::session_state::Blocklist::empty(),
        "example.com",
        &[],
    )
    .await;
    assert_eq!(summary.queued, 1);

    // Step 6: the new pending row carries T1, NOT flush/expiry time.
    let rows = storage.list(&alice_bare).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].original_receipt_at, t1,
        "promoted row's original_receipt_at MUST be the source row's T1, \
         NOT the flush/drain/expiry wall-clock"
    );
}

// ── ADR-0017 Phase 3 Slice 5 FIX 3 (council-adjudicated): fenced Q6
// promotion insert — duplicate-promotion (double-janitor) prevention ──

// ── Issue #1122: transient MAM failure vs genuine tombstone miss ────
//
// The archive resolver must distinguish a transient MAM storage
// error (release the row so the next flush retries) from a genuine
// miss / unparseable row (poison pill: delete). Collapsing both into
// "unresolved" meant a momentary MAM outage permanently destroyed
// queued offline mail.

use std::sync::atomic::{AtomicU32, Ordering};
use waddle_xmpp::mam::storage::{InMemoryMamStorage, MamStorage, MamStorageError, StoreOutcome};
use waddle_xmpp_core::mam::ArchivedMessage;

/// MAM storage wrapper that fails `get_message_by_archive_or_stanza_id`
/// with a configurable error (default: transient `Database`) for the
/// first `failures_remaining` lookups, then delegates to the inner
/// in-memory storage. Every other operation delegates unconditionally.
struct LookupOutageMamStorage {
    inner: InMemoryMamStorage,
    failures_remaining: AtomicU32,
    make_error: fn() -> MamStorageError,
}

impl LookupOutageMamStorage {
    fn new(inner: InMemoryMamStorage, failures: u32) -> Self {
        Self::with_error(inner, failures, || {
            MamStorageError::Database("simulated transient MAM outage".to_string())
        })
    }

    /// Like [`Self::new`] but failing lookups return the error produced
    /// by `make_error` (e.g. `Serialization` to simulate a corrupt
    /// archive row whose column decode fails on every attempt).
    fn with_error(
        inner: InMemoryMamStorage,
        failures: u32,
        make_error: fn() -> MamStorageError,
    ) -> Self {
        Self {
            inner,
            failures_remaining: AtomicU32::new(failures),
            make_error,
        }
    }
}

#[async_trait::async_trait]
impl MamStorage for LookupOutageMamStorage {
    async fn store_message(
        &self,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
    ) -> Result<StoreOutcome, MamStorageError> {
        self.inner.store_message(archive_jid, message).await
    }
    async fn query_messages(
        &self,
        archive_jid: &BareJid,
        archive_kind: waddle_xmpp::mam::MamArchiveKind,
        query: &waddle_xmpp_core::mam::MamQuery,
    ) -> Result<waddle_xmpp_core::mam::MamResult, MamStorageError> {
        self.inner
            .query_messages(archive_jid, archive_kind, query)
            .await
    }
    async fn get_message(
        &self,
        archive_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        self.inner.get_message(archive_id).await
    }
    async fn replace_with_tombstone(
        &self,
        archive_id: &str,
        tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
    ) -> Result<bool, MamStorageError> {
        self.inner
            .replace_with_tombstone(archive_id, tombstone)
            .await
    }
    async fn replace_with_terminal_tombstone(
        &self,
        archive_id: &str,
        tombstone: waddle_xmpp_core::mam::ArchivedTombstone,
    ) -> Result<waddle_xmpp::mam::TerminalTombstoneOutcome, MamStorageError> {
        self.inner
            .replace_with_terminal_tombstone(archive_id, tombstone)
            .await
    }
    async fn get_message_by_stanza_id(
        &self,
        archive_jid: &BareJid,
        stanza_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        self.inner
            .get_message_by_stanza_id(archive_jid, stanza_id)
            .await
    }
    async fn get_message_by_message_id(
        &self,
        archive_jid: &BareJid,
        message_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        self.inner
            .get_message_by_message_id(archive_jid, message_id)
            .await
    }
    async fn get_message_by_sender_and_origin_id(
        &self,
        archive_jid: &BareJid,
        archive_kind: waddle_xmpp::mam::MamArchiveKind,
        sender: &jid::Jid,
        origin_id: &waddle_xmpp_core::xep0359::OriginId,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        self.inner
            .get_message_by_sender_and_origin_id(archive_jid, archive_kind, sender, origin_id)
            .await
    }
    async fn get_message_by_archive_or_stanza_id(
        &self,
        archive_jid: &BareJid,
        stanza_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let remaining = self.failures_remaining.load(Ordering::Acquire);
        if remaining > 0 {
            self.failures_remaining
                .store(remaining - 1, Ordering::Release);
            return Err((self.make_error)());
        }
        self.inner
            .get_message_by_archive_or_stanza_id(archive_jid, stanza_id)
            .await
    }
    async fn count_messages(&self, room_jid: &BareJid) -> Result<u32, MamStorageError> {
        self.inner.count_messages(room_jid).await
    }
}

/// Seed the given MAM storage with an archived copy of a chat message
/// addressed to `recipient`, retrievable by `archive_id` via
/// `get_message_by_archive_or_stanza_id`. `stanza_xml` overrides the
/// preserved wire XML (pass `None` to leave the column empty, or
/// garbage to simulate a corrupt row).
async fn seed_archived_message(
    mam: &dyn MamStorage,
    recipient: &str,
    archive_id: &str,
    stanza_xml: Option<String>,
) {
    let recipient_bare = bare(recipient);
    let mut archived = ArchivedMessage::for_test(
        "bob@elsewhere/x".parse::<jid::Jid>().expect("jid"),
        jid::Jid::from(recipient_bare.clone()),
    );
    archived.id = archive_id.to_string();
    archived.stanza_id = Some(StanzaId::new(
        archive_id,
        jid::Jid::from(recipient_bare.clone()),
    ));
    archived.stanza_xml = stanza_xml;
    mam.store_message(&recipient_bare, &archived)
        .await
        .expect("seed archived message");
}

fn valid_archived_stanza_xml(recipient: &str, body: &str) -> String {
    transient_message_xml(recipient, body)
}

#[tokio::test]
async fn flush_archived_row_transient_resolver_error_releases_row_for_retry() {
    // Issue #1122 core repro: MAM lookup errors (outage), the row
    // must be RELEASED for the next flush — not poison-pill-deleted.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-1"))
        .await
        .unwrap();

    // MAM storage that always fails the lookup.
    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::new(
        InMemoryMamStorage::new(),
        u32::MAX,
    ));
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-mam-outage");

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;

    assert_eq!(outcome.claimed, 1);
    assert_eq!(outcome.pushed, 0);
    assert_eq!(
        outcome.unresolved, 0,
        "transient MAM error must NOT count as an unresolved poison pill"
    );
    assert_eq!(
        outcome.deferred_transient, 1,
        "transient MAM error must be counted as a deferred row"
    );
    assert!(rx.try_recv().is_err(), "nothing pushed during the outage");

    // The row survives AND its claim is released so the next flush
    // (or another recovering resource) can re-claim it.
    let rows = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(rows.len(), 1, "row must not be deleted on transient error");
    assert!(
        rows[0].flushed_in_session.is_none(),
        "row must be released for re-claim on the next flush"
    );
}

#[tokio::test]
async fn flush_archived_row_genuine_mam_miss_is_poison_pill_deleted() {
    // Genuine tombstone miss (`Ok(None)` from MAM): the original
    // stanza is unrecoverable — keep the poison-pill delete so the
    // flush loop never wedges on the row.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-missing"))
        .await
        .unwrap();

    let mam: Arc<dyn MamStorage> = Arc::new(InMemoryMamStorage::new()); // empty archive
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-mam-miss");

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;

    assert_eq!(outcome.unresolved, 1);
    assert_eq!(outcome.deferred_transient, 0);
    assert_eq!(
        storage.count(&bare("alice@example.com")).await.unwrap(),
        0,
        "genuine miss is a poison pill: row deleted"
    );
}

#[tokio::test]
async fn flush_archived_row_unparseable_stanza_xml_is_poison_pill() {
    // Corrupt archive rows (garbage / absent stanza_xml) are
    // unrecoverable — poison-pill delete, never retry-loop.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-garbage"))
        .await
        .unwrap();
    storage
        .insert(archived_row("alice@example.com", "archive-no-xml"))
        .await
        .unwrap();

    let mam_inner = InMemoryMamStorage::new();
    seed_archived_message(
        &mam_inner,
        "alice@example.com",
        "archive-garbage",
        Some("<<<definitely-not-xml".to_string()),
    )
    .await;
    seed_archived_message(&mam_inner, "alice@example.com", "archive-no-xml", None).await;
    let mam: Arc<dyn MamStorage> = Arc::new(mam_inner);
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-mam-corrupt");

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;

    assert_eq!(outcome.unresolved, 2);
    assert_eq!(outcome.deferred_transient, 0);
    assert_eq!(
        storage.count(&bare("alice@example.com")).await.unwrap(),
        0,
        "unparseable rows are poison pills: deleted, not retried"
    );
}

#[tokio::test]
async fn flush_brief_mam_outage_preserves_offline_message() {
    // End-to-end issue #1122 guarantee: a MAM outage during one flush
    // loses no mail — the next flush re-claims the released row,
    // resolves it, and delivers it via the normal SM-ack lifecycle.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-1"))
        .await
        .unwrap();

    let mam_inner = InMemoryMamStorage::new();
    seed_archived_message(
        &mam_inner,
        "alice@example.com",
        "archive-1",
        Some(valid_archived_stanza_xml(
            "alice@example.com",
            "survived-the-outage",
        )),
    )
    .await;
    // Fail exactly the first lookup, then recover.
    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::new(mam_inner, 1));
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-brief-outage");

    // Flush #1: outage — nothing delivered, nothing lost.
    let first = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;
    assert_eq!(first.deferred_transient, 1);
    assert_eq!(first.pushed, 0);
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);

    // Flush #2: MAM is back — the released row is re-claimed and
    // delivered.
    let second = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;
    assert_eq!(second.claimed, 1);
    assert_eq!(second.pushed, 1);
    assert_eq!(second.deferred_transient, 0);
    assert_eq!(second.unresolved, 0);

    let pushed = rx.try_recv().expect("replay stanza delivered");
    match &pushed.stanza {
        waddle_xmpp::Stanza::Message(m) => {
            assert_eq!(
                m.bodies.get("").map(|b| b.as_str()),
                Some("survived-the-outage")
            );
        }
        other => panic!("expected Message replay, got {other:?}"),
    }

    // Locked Q7b: after delivery the row stays claimed by the SM
    // session; only the normal SM-ack path removes it.
    let rows = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].flushed_in_session.as_ref(), Some(&sm_session));
    storage
        .delete_acked_in_window(
            &sm_session,
            0,
            u32::MAX,
            waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable,
        )
        .await
        .unwrap();
}

// ── Adversarial review R1 (#1122 follow-up): transient MAM failure is
// batch-fatal. pending_delivery is FIFO (XEP-0160 §3 order of
// receipt): releasing a failing Archived row while delivering later
// rows would break delivery order, and a hard MAM outage would mean
// one failing lookup per archived row awaited inline in the presence
// handler. The first Err aborts the flush and releases everything
// still undelivered.

fn body_of(stanza: &waddle_xmpp::Stanza) -> String {
    match stanza {
        waddle_xmpp::Stanza::Message(m) => m
            .bodies
            .get("")
            .map(|b| b.as_str().to_string())
            .unwrap_or_default(),
        other => panic!("expected Message replay, got {other:?}"),
    }
}

#[tokio::test]
async fn flush_transient_error_aborts_batch_releases_remaining_rows_and_preserves_fifo() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(transient_row("alice@example.com", "first"))
        .await
        .unwrap();
    storage
        .insert(archived_row("alice@example.com", "archive-mid"))
        .await
        .unwrap();
    storage
        .insert(transient_row("alice@example.com", "third"))
        .await
        .unwrap();

    let mam_inner = InMemoryMamStorage::new();
    seed_archived_message(
        &mam_inner,
        "alice@example.com",
        "archive-mid",
        Some(valid_archived_stanza_xml("alice@example.com", "second")),
    )
    .await;
    // Fail exactly the first lookup (the "archive-mid" row), then recover.
    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::new(mam_inner, 1));
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-batch-abort");

    let first = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;

    assert_eq!(first.claimed, 3);
    assert_eq!(
        first.pushed, 1,
        "row delivered before the failure stays delivered"
    );
    assert_eq!(
        first.unresolved, 0,
        "transient failure must never poison-pill"
    );
    assert_eq!(
        first.deferred_transient, 2,
        "failing row AND all later claimed rows are deferred"
    );
    assert_eq!(
        body_of(&rx.try_recv().expect("first row delivered").stanza),
        "first"
    );
    assert!(
        rx.try_recv().is_err(),
        "batch aborted: no row after the failure is delivered in this flush"
    );

    // Nothing deleted; the failing row and its successors are released
    // (re-claimable), the delivered row stays claimed for the SM ack.
    let rows = storage.list(&bare("alice@example.com")).await.unwrap();
    assert_eq!(rows.len(), 3, "no row deleted on transient failure");
    let released = rows
        .iter()
        .filter(|r| r.flushed_in_session.is_none())
        .count();
    assert_eq!(released, 2, "failing + subsequent rows released for retry");

    // Retry flush with MAM recovered: FIFO preserved — "second" is
    // delivered before "third".
    let second = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;
    assert_eq!(second.claimed, 2);
    assert_eq!(second.pushed, 2);
    assert_eq!(second.deferred_transient, 0);
    assert_eq!(second.unresolved, 0);
    assert_eq!(
        body_of(
            &rx.try_recv()
                .expect("archived row delivered on retry")
                .stanza
        ),
        "second"
    );
    assert_eq!(
        body_of(&rx.try_recv().expect("later row delivered on retry").stanza),
        "third"
    );
}

// ── Adversarial review R3 (#1122 follow-up): decode corruption is
// permanent, not transient. The production lookup surfaces row-content
// corruption (decode_sqlite_message_row / decode_postgres_message_row
// on a bad timestamp/JID column) as MamStorageError::Serialization;
// retrying can never succeed, so it must take the loud poison-pill
// path — not the "no mail lost" transient counter.

#[tokio::test]
async fn flush_archived_row_serialization_error_is_poison_pill_not_transient() {
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-corrupt"))
        .await
        .unwrap();

    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::with_error(
        InMemoryMamStorage::new(),
        u32::MAX,
        || MamStorageError::Serialization("bad timestamp column".to_string()),
    ));
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let sm_session = SmSessionId::new("sm-stream-corrupt-decode");

    let outcome = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;

    assert_eq!(outcome.unresolved, 1, "decode corruption is a poison pill");
    assert_eq!(
        outcome.deferred_transient, 0,
        "decode corruption must NOT count as transient"
    );
    assert!(rx.try_recv().is_err(), "nothing deliverable");
    assert_eq!(
        storage.count(&bare("alice@example.com")).await.unwrap(),
        0,
        "corrupt row deleted, never released-and-retried forever"
    );
}

#[tokio::test]
async fn archive_resolver_maps_invalid_query_to_permanent_miss() {
    // InvalidQuery, like Serialization, cannot succeed on retry — the
    // resolver reports a definitive miss (poison pill), not Err.
    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::with_error(
        InMemoryMamStorage::new(),
        u32::MAX,
        || MamStorageError::InvalidQuery("unusable stored id".to_string()),
    ));
    let resolver = MamArchiveResolver { mam_storage: mam };
    let recipient = bare("alice@example.com");
    let stanza_id = StanzaId::new("archive-bad-query", jid::Jid::from(recipient));
    let resolved = resolver
        .resolve(&stanza_id)
        .await
        .expect("permanent decode failure must be Ok(None), not a retryable Err");
    assert!(resolved.is_none());
}

// ── Adversarial review R2 (#1122 follow-up): deferred rows must be
// retryable within a live session. `claim_offline_flush()` is a
// once-per-connection CAS, so after a transient MAM blip the presence
// handler resets it (when `deferred_transient > 0`) and the client's
// next presence update re-attempts the flush.

#[tokio::test]
async fn reset_offline_flush_reopens_the_once_per_session_cas() {
    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let entry = registry.entry(&resource).expect("registered entry");

    assert!(entry.claim_offline_flush(), "first claim wins");
    assert!(!entry.claim_offline_flush(), "CAS: second claim loses");
    entry.reset_offline_flush();
    assert!(
        entry.claim_offline_flush(),
        "reset re-opens the CAS for the next presence update"
    );
    assert!(!entry.claim_offline_flush(), "and it is again once-only");
}

#[tokio::test]
async fn transient_deferral_plus_cas_reset_delivers_on_next_presence_flush() {
    // Mirrors `maybe_flush_pending_delivery`: claim the CAS, flush
    // (MAM outage → deferral), reset the CAS because
    // `deferred_transient > 0`, then the next presence update's claim
    // succeeds and the retry flush delivers.
    let storage: Arc<dyn PendingDeliveryStorage> =
        Arc::new(InMemoryPendingDeliveryStorage::unlimited());
    storage
        .insert(archived_row("alice@example.com", "archive-1"))
        .await
        .unwrap();

    let mam_inner = InMemoryMamStorage::new();
    seed_archived_message(
        &mam_inner,
        "alice@example.com",
        "archive-1",
        Some(valid_archived_stanza_xml(
            "alice@example.com",
            "after-the-blip",
        )),
    )
    .await;
    // Fail exactly the first lookup, then recover.
    let mam: Arc<dyn MamStorage> = Arc::new(LookupOutageMamStorage::new(mam_inner, 1));
    let resolver = MamArchiveResolver { mam_storage: mam };

    let registry = ConnectionRegistry::new();
    let resource = full("alice@example.com/web");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    registry.register(resource.clone(), tx);
    let entry = registry.entry(&resource).expect("registered entry");
    let sm_session = SmSessionId::new("sm-stream-cas-reset");

    assert!(
        entry.claim_offline_flush(),
        "fresh session claims the flush"
    );
    let first = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;
    assert_eq!(first.deferred_transient, 1);
    assert_eq!(first.pushed, 0);

    // The presence handler's contract: deferral re-opens the CAS.
    entry.reset_offline_flush();
    assert!(
        entry.claim_offline_flush(),
        "next presence update re-claims after a deferral"
    );

    let second = flush_for_resource(
        &storage,
        &registry,
        &bare("alice@example.com"),
        &resource,
        FlushContext {
            dispatch_gate: None,
            server_domain: "example.com",
            sm_session: Some(&sm_session),
            blocking_storage: None,
            owner: None,
            archive_resolver: &resolver,
        },
    )
    .await;
    assert_eq!(second.pushed, 1);
    assert_eq!(second.deferred_transient, 0);
    assert_eq!(
        body_of(&rx.try_recv().expect("delivered on retry").stanza),
        "after-the-blip"
    );
}

fn transient_dm_row_with_id(recipient: &str, wire_id: &str, body: &str) -> PendingRow {
    let mut m = Message::new(Some(recipient.parse::<jid::Jid>().expect("jid")));
    m.from = Some("bob@elsewhere/x".parse::<jid::Jid>().expect("jid"));
    m.id = Some(xmpp_parsers::message::Id(wire_id.to_string()));
    m.type_ = MessageType::Chat;
    m.bodies
        .insert(xmpp_parsers::message::Lang(String::new()), body.to_string());
    PendingRow {
        id: PendingRowId::fresh(),
        recipient: bare(recipient),
        original_receipt_at: Utc::now(),
        payload: PendingPayload::Transient(Box::new(m)),
        flushed_in_session: None,
        outbound_sequence: None,
    }
}

async fn assert_ambiguous_release_across_storage_handles(storage: DatabasePendingDeliveryStorage) {
    // Reopening an existing pre-token schema must add the nullable fence.
    storage
        .database()
        .guard()
        .await
        .expect("bootstrap fixture connection")
        .execute("ALTER TABLE pending_delivery DROP COLUMN claim_token", ())
        .await
        .expect("model the pre-token schema");
    // Separate storage objects have independent process-local coordination.
    // Safety must come from the durable token predicate on the shared row.
    let successor =
        DatabasePendingDeliveryStorage::from_database(storage.database(), QuotaPolicy::Unlimited)
            .await
            .expect("open independent successor storage handle");
    let recipient = bare("alice@example.com");
    let session = SmSessionId::new("same-resumed-stream");
    let original_token = PendingClaimToken::fresh();
    let successor_token = PendingClaimToken::fresh();
    let original = storage
        .claim_archive_ordered_batch_for_session(&recipient, &session, &original_token, 1)
        .await
        .expect("original node claims first row");
    let id = &original[0].id;
    assert_eq!(
        storage
            .release_unpushed_row_if_session(id, &session, &original_token)
            .await
            .expect("release commits but caller loses response"),
        1
    );
    let replacement = successor
        .claim_archive_ordered_batch_for_session(&recipient, &session, &successor_token, 1)
        .await
        .expect("resumed stream reclaims on successor node");
    assert_eq!(&replacement[0].id, id);
    assert_eq!(replacement[0].outbound_sequence, None);
    assert_eq!(
        storage
            .release_unpushed_row_if_session(id, &session, &original_token)
            .await
            .expect("old node retries ambiguous release"),
        0
    );
    let current = successor
        .list(&recipient)
        .await
        .expect("list successor claim");
    assert_eq!(
        current
            .iter()
            .find(|row| &row.id == id)
            .expect("preserved row")
            .flushed_in_session
            .as_ref(),
        Some(&session)
    );
    successor
        .record_pushed_at(id, 1)
        .await
        .expect("stamp successor delivery");
    assert_eq!(
        successor
            .delete_acked_in_window(
                &session,
                0,
                1,
                waddle_xmpp::pending_delivery::storage::PendingAckAuthority::NonResumable
            )
            .await
            .expect("ack preserved claim"),
        1
    );

    // Ordinary claims invalidate a preceding ordered claim token as well.
    let last = storage
        .claim_archive_ordered_batch_for_session(&recipient, &session, &original_token, 1)
        .await
        .expect("claim remaining row");
    let last_id = &last[0].id;
    storage
        .release_row(last_id)
        .await
        .expect("release ordered claim");
    successor
        .claim_batch_for_session(&recipient, &session, None, 1)
        .await
        .expect("ordinary batch reclaims");
    assert_eq!(
        storage
            .release_unpushed_row_if_session(last_id, &session, &original_token)
            .await
            .expect("old token cannot release ordinary batch"),
        0
    );
    successor
        .release_claim(&session)
        .await
        .expect("clear ordinary batch");
    storage
        .claim_archive_ordered_batch_for_session(&recipient, &session, &original_token, 1)
        .await
        .expect("ordered claim before whole-session reclaim");
    storage
        .release_row(last_id)
        .await
        .expect("release ordered claim again");
    successor
        .claim_for_session(&recipient, &session)
        .await
        .expect("ordinary whole-session claim");
    assert_eq!(
        storage
            .release_unpushed_row_if_session(last_id, &session, &original_token)
            .await
            .expect("old token cannot release whole-session claim"),
        0
    );
}

struct ReclaimBeforeOffer {
    storage: Arc<dyn PendingDeliveryStorage>,
    token: PendingClaimToken,
}

#[async_trait]
impl PendingDispatchGate for ReclaimBeforeOffer {
    async fn check_turn(
        &self,
        row: &PendingRow,
        _resource: &FullJid,
        stream: Option<&SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        let stream = stream.expect("SM fixture");
        self.storage.release_claim(stream).await?;
        let replacement = self
            .storage
            .claim_archive_ordered_batch_for_session(&row.recipient, stream, &self.token, 1)
            .await?;
        assert_eq!(replacement[0].id, row.id);
        Ok(PendingDispatchReadiness::Ready)
    }
}

async fn assert_atomic_pending_admission(
    storage: DatabasePendingDeliveryStorage,
    other: DatabasePendingDeliveryStorage,
) {
    let recipient = bare("alice@example.com");
    let first_session = SmSessionId::new("admission-one");
    let second_session = SmSessionId::new("admission-two");
    let first_token = PendingClaimToken::fresh();
    let second_token = PendingClaimToken::fresh();
    let (one, two) = tokio::join!(
        storage.claim_archive_ordered_batch_for_session(
            &recipient,
            &first_session,
            &first_token,
            1
        ),
        other.claim_archive_ordered_batch_for_session(
            &recipient,
            &second_session,
            &second_token,
            2
        ),
    );
    let winner = match (one, two) {
        (Ok(rows), Err(PendingStorageError::ClaimContended))
        | (Err(PendingStorageError::ClaimContended), Ok(rows)) => rows,
        outcomes => panic!("exactly one recipient admission may proceed: {outcomes:?}"),
    };
    assert!(!winner.is_empty());
    for (index, row) in winner.iter().enumerate() {
        storage
            .record_pushed_at(&row.id, index as u32 + 1)
            .await
            .expect("writer sequences winner");
    }
    other
        .claim_archive_ordered_batch_for_session(
            &recipient,
            &second_session,
            &PendingClaimToken::fresh(),
            2,
        )
        .await
        .expect("sequenced prefix permits next batch");
}

struct CountTransientArchiveFailure(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl ArchiveResolver for CountTransientArchiveFailure {
    async fn resolve(&self, _id: &StanzaId) -> Result<Option<Message>, ArchiveResolveError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ArchiveResolveError::Storage(
            waddle_xmpp::mam::storage::MamStorageError::Database(
                "transient fixture failure".into(),
            ),
        ))
    }
}
