use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use jid::FullJid;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    IngressCustodyDisposition, KeyedSnapshotOutcome, PersistedIngressAppend, PersistedSession,
    PersistedUnackedStanza, SmPersistenceError, SmPersistenceStorage,
};
use waddle_xmpp::stream_management::{SmIngressAppendKey, SmIngressReceiptKind};
use waddle_xmpp::Stanza;
use xmpp_parsers::presence::Show;

use crate::db::{Database, Value};
use crate::sm_persistence::DatabaseSmPersistence;

fn full(s: &str) -> FullJid {
    s.parse().unwrap()
}

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 1, 12, 30, 0).unwrap()
}

fn fixed_occupancy_session() -> waddle_xmpp_core::OccupancySessionGeneration {
    waddle_xmpp_core::OccupancySessionGeneration::from_uuid(
        uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").expect("uuid"),
    )
}

fn fixture_session(stream_id: &str) -> PersistedSession {
    PersistedSession {
        stream_id: SmSessionId::new(stream_id),
        user_id: "alice".to_string(),
        jid: full("alice@example.com/web"),
        occupancy_session: fixed_occupancy_session(),
        inbound_count: 7,
        outbound_count: 12,
        last_acked: 10,
        replay_gap_through: Some(9),
        max_resume_time: Some(60),
        detached_at: fixed_time(),
        max_resume_duration: Duration::from_secs(60),
        carbons_enabled: true,
        roster_interested: true,
        blocklist_interested: true,
        presence_available: true,
        presence_show: Some(Show::Chat),
        presence_status: Some("at the keyboard".to_string()),
        presence_priority: 5,
        presence_payloads: Vec::new(),
    }
}

fn fixture_unacked(stream_id: &str, sequence: u32) -> PersistedUnackedStanza {
    let mut message = xmpp_parsers::message::Message::new(None::<jid::Jid>);
    message
        .bodies
        .insert(xmpp_parsers::message::Lang::new(), format!("m{sequence}"));
    PersistedUnackedStanza {
        provenance: Default::default(),
        ingress_receipts: Vec::new(),
        stream_id: SmSessionId::new(stream_id),
        sequence,
        stanza: Box::new(Stanza::Message(message)).into(),
        original_receipt_at: fixed_time(),
    }
}

fn append_for(session: &PersistedSession) -> PersistedIngressAppend {
    PersistedIngressAppend {
        key: SmIngressAppendKey {
            message_key: MessageKey::new(),
            kind: SmIngressReceiptKind::from_storage(3),
            semantic_identity_hash: [7; 32],
            resource: session.jid.clone(),
        },
        accepting_stream: session.stream_id.clone(),
        sequence: 12,
        payload: fixture_unacked(session.stream_id.as_str(), 12)
            .stanza
            .into_stanza(),
        original_receipt_at: fixed_time(),
        disposition: IngressCustodyDisposition::Pending,
        appended_at: fixed_time(),
    }
}

async fn snapshot(db: &Database, stream: &SmSessionId) -> Vec<Vec<Value>> {
    let conn = db.guard().await.expect("guard");
    let mut values = Vec::new();
    for (sql, count) in [
        ("SELECT user_id, full_jid, occupancy_session, inbound_count, outbound_count, last_acked, max_resume_secs, detached_at_ms, max_resume_duration_ms, carbons_enabled, roster_interested, blocklist_interested, presence_available, presence_show, presence_status, presence_priority, replay_gap_through, presence_payloads FROM sm_sessions WHERE stream_id = ?", 18),
        ("SELECT sequence, stanza_xml, original_receipt_at_ms, ingress_receipts FROM sm_unacked WHERE stream_id = ? ORDER BY sequence", 4),
    ] {
        let mut rows = conn.query(sql, crate::db_params![stream.to_string()]).await.expect("schema query");
        while let Some(row) = rows.next().await.expect("row fetch") {
            values.push((0..count).map(|index| row.value(index).expect("column decode")).collect());
        }
    }
    values
}

/// The canonical lock arbitrates live queue attempts against *new* detached
/// delivery, while accepted frames retain their independent custody path.
async fn live_attempt_interlock(
    fixture: crate::ingress::test_support::IngressFixture,
    storage: Box<dyn SmPersistenceStorage>,
) {
    use crate::ingress::commit::commit_submission;
    use crate::ingress::receipt_key;
    use crate::ingress_uow::{SendAttemptRepository, SendClaim, SendObligation};
    use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
    use waddle_xmpp::ownership::NodeIdentity;

    for state in [0, 1, 2] {
        let mut session = fixture_session(&format!("live-interlock-{state}"));
        session.jid = "juliet@example.com/phone".parse().expect("recipient");
        storage
            .store_session_atomic(
                session.clone(),
                vec![fixture_unacked(session.stream_id.as_str(), 11)],
            )
            .await
            .expect("baseline");
        let before = snapshot(&fixture.db, &session.stream_id).await;
        let intent = IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: session.jid.to_bare(),
            fanout: vec![session.jid.clone()],
            route_identity: EffectMessageIdentity::capture_ordinal(1),
        };
        let mut submission = fixture.submission(None, "interlocked delivery");
        submission.plan.intents = vec![intent.clone()];
        let decision = commit_submission(&fixture.uow, &submission, 1)
            .await
            .expect("canonical message");
        let receipt = receipt_key(&intent).expect("receipt");
        let obligation = SendObligation {
            message: decision.message_key.expect("message"),
            receipt,
            recipient: session.jid.clone(),
        };
        let mut tx = fixture.uow.begin().await.expect("claim transaction");
        let SendClaim::Acquired(lease) = SendAttemptRepository::claim(
            &mut tx,
            &obligation,
            &NodeIdentity::new("interlock", "owner"),
            Duration::from_secs(60),
        )
        .await
        .expect("claim") else {
            panic!("fresh lease")
        };
        if state > 0 {
            assert!(SendAttemptRepository::start(&mut tx, &lease)
                .await
                .expect("start"));
        }
        if state > 1 {
            assert!(SendAttemptRepository::complete(&mut tx, &lease)
                .await
                .expect("complete"));
        }
        let mut append = append_for(&session);
        append.key = SmIngressAppendKey {
            message_key: obligation.message,
            kind: SmIngressReceiptKind::from_storage(obligation.receipt.kind.to_storage()),
            semantic_identity_hash: obligation.receipt.semantic_identity_hash,
            resource: session.jid.clone(),
        };
        session.outbound_count = 13;
        let attempted_append = storage.store_session_atomic_with_ingress_delivery(
            session.clone(),
            vec![fixture_unacked(session.stream_id.as_str(), 13)],
            append.clone(),
        );
        tokio::pin!(attempted_append);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut attempted_append)
                .await
                .is_err(),
            "detached allocation must wait for the live claim transaction"
        );
        tx.commit().await.expect("commit attempt");
        let result = tokio::time::timeout(Duration::from_secs(5), &mut attempted_append)
            .await
            .expect("detached write resolves after live commit");
        assert!(
            matches!(result, Err(SmPersistenceError::IngressDeliveryBlocked)),
            "live state {state} must not accept detached delivery: {result:?}"
        );
        assert_eq!(snapshot(&fixture.db, &session.stream_id).await, before);
        assert!(storage
            .get_ingress_append(&append.key)
            .await
            .expect("ledger")
            .is_none());
        fixture
            .execute("UPDATE ingress_send_attempts SET expires_at_ms = 0", ())
            .await;
        if state < 2 {
            assert_eq!(
                storage
                    .store_session_atomic_with_ingress_delivery(
                        session.clone(),
                        vec![fixture_unacked(session.stream_id.as_str(), 13)],
                        append.clone()
                    )
                    .await
                    .expect("expired unfinished attempt permits custody"),
                KeyedSnapshotOutcome::Committed
            );
            // The old lease cannot start after the detached path took custody.
            let mut tx = fixture.uow.begin().await.expect("stale start");
            assert!(!SendAttemptRepository::start(&mut tx, &lease)
                .await
                .expect("stale start rejected"));
            tx.commit().await.expect("commit stale start");
        } else {
            assert!(
                matches!(
                    storage
                        .store_session_atomic_with_ingress_delivery(
                            session.clone(),
                            vec![],
                            append.clone()
                        )
                        .await,
                    Err(SmPersistenceError::IngressDeliveryBlocked)
                ),
                "expiry never clears an attempted delivery"
            );
            assert_eq!(snapshot(&fixture.db, &session.stream_id).await, before);
            assert_eq!(
                storage
                    .store_session_atomic_with_ingress_append(
                        session.clone(),
                        vec![fixture_unacked(session.stream_id.as_str(), 13)],
                        append.clone()
                    )
                    .await
                    .expect("already accepted frame must retain custody"),
                KeyedSnapshotOutcome::Committed
            );
        }
        assert_eq!(
            storage
                .get_ingress_append(&append.key)
                .await
                .expect("custody"),
            Some(append)
        );
    }
    let session = fixture_session("missing-canonical");
    let append = append_for(&session);
    assert!(storage
        .store_session_atomic_with_ingress_delivery(session.clone(), vec![], append.clone())
        .await
        .is_err());
    assert!(storage
        .get_session(&session.stream_id)
        .await
        .expect("missing session")
        .is_none());
    assert!(storage
        .get_ingress_append(&append.key)
        .await
        .expect("missing custody")
        .is_none());
    drop(storage);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_live_attempt_blocks_new_detached_delivery() {
    let fixture = crate::ingress::test_support::IngressFixture::sqlite().await;
    let storage = DatabaseSmPersistence::from_database(fixture.db.clone())
        .await
        .expect("SM storage");
    live_attempt_interlock(fixture, Box::new(storage)).await;
}

/// A stale executor has passed its status read before another transaction hands
/// the obligation to offline custody and retires its expired send attempt.
async fn completed_handoff_blocks_stale_detached_append(
    fixture: crate::ingress::test_support::IngressFixture,
    storage: Box<dyn SmPersistenceStorage>,
) {
    use crate::ingress::commit::commit_submission;
    use crate::ingress::receipt_key;
    use crate::ingress_uow::{
        CanonicalMessageRepository, DeliveryProgressRepository, EffectReceiptRepository,
        PendingReceiptRepository, SendAttemptRepository, SendClaim, SendObligation,
    };
    use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
    use waddle_xmpp::ownership::NodeIdentity;
    use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
    use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
    let pending = crate::pending_delivery::DatabasePendingDeliveryStorage::from_database(
        fixture.db.clone(),
        QuotaPolicy::Unlimited,
    )
    .await
    .expect("pending storage");
    for aggregate in [false, true] {
        let mut session = fixture_session(&format!("settled-handoff-{aggregate}"));
        session.jid = "juliet@example.com/phone".parse().expect("target");
        let sibling = "juliet@example.com/laptop"
            .parse::<jid::FullJid>()
            .expect("sibling");
        storage
            .store_session_atomic(
                session.clone(),
                vec![fixture_unacked(session.stream_id.as_str(), 11)],
            )
            .await
            .expect("prior snapshot");
        let before = snapshot(&fixture.db, &session.stream_id).await;
        let intent = IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: session.jid.to_bare(),
            fanout: vec![session.jid.clone(), sibling.clone()],
            route_identity: EffectMessageIdentity::capture_ordinal(1),
        };
        let mut submission = fixture.submission(None, "handoff replaces unknown send");
        waddle_xmpp::xep::xep0334::add_hint(
            &mut submission.plan.sanitized_message,
            waddle_xmpp::xep::xep0334::Hint::NoPermanentStore,
        );
        submission.plan.intents = vec![intent.clone()];
        let decision = commit_submission(&fixture.uow, &submission, 1)
            .await
            .expect("canonical authority");
        let obligation = SendObligation {
            message: decision.message_key.expect("key"),
            receipt: receipt_key(&intent).expect("receipt"),
            recipient: session.jid.clone(),
        };
        let mut claim = fixture.uow.begin().await.expect("claim transaction");
        let SendClaim::Acquired(lease) = SendAttemptRepository::claim(
            &mut claim,
            &obligation,
            &NodeIdentity::new("sender", "before-crash"),
            Duration::from_secs(60),
        )
        .await
        .expect("claim") else {
            panic!("fresh claim");
        };
        assert!(SendAttemptRepository::start(&mut claim, &lease)
            .await
            .expect("start"));
        claim.commit().await.expect("start commit");
        fixture
            .execute("UPDATE ingress_send_attempts SET expires_at_ms = 0", ())
            .await;
        let mut append = append_for(&session);
        append.key = SmIngressAppendKey {
            message_key: obligation.message,
            kind: SmIngressReceiptKind::from_storage(obligation.receipt.kind.to_storage()),
            semantic_identity_hash: obligation.receipt.semantic_identity_hash,
            resource: session.jid.clone(),
        };
        let context = crate::server::routes::interpret::SmIngressAppendContext {
            message_key: obligation.message,
            receipt: obligation.receipt.clone(),
            received_at: None,
            archive_positions: vec![],
            dispatch_stream: None,
            authority: crate::ingress::append_authority::AppendAuthority::Verified,
        };
        assert_eq!(
            crate::ingress::live_delivery::live_delivery_status(
                &fixture.uow,
                None,
                &context,
                &session.jid
            )
            .await
            .expect("stale executor status"),
            None
        );
        let mut handoff = fixture.uow.begin().await.expect("handoff transaction");
        assert!(
            CanonicalMessageRepository::lock(&mut handoff, obligation.message)
                .await
                .expect("handoff canonical lock")
        );
        let pending_row = PendingRow {
            id: PendingRowId::new(obligation.message.to_storage().to_string()),
            recipient: session.jid.to_bare(),
            original_receipt_at: fixed_time(),
            payload: PendingPayload::Transient(Box::new(submission.plan.sanitized_message.clone())),
            flushed_in_session: None,
            outbound_sequence: None,
        };
        PendingReceiptRepository::insert(&mut handoff, &pending_row, QuotaPolicy::Unlimited)
            .await
            .expect("offline custody");
        if aggregate {
            // An aggregate settlement is independently authoritative even if
            // individual progress is absent (e.g. a route policy discard).
            EffectReceiptRepository::record_receipt(
                &mut handoff,
                obligation.message,
                obligation.receipt.kind,
                &obligation.receipt.semantic_identity_hash,
            )
            .await
            .expect("aggregate settlement");
        } else {
            DeliveryProgressRepository::record(
                &mut handoff,
                obligation.message,
                &obligation.receipt,
                std::slice::from_ref(&session.jid),
            )
            .await
            .expect("handoff progress");
        }
        SendAttemptRepository::retire_expired_attempt(&mut handoff, &obligation)
            .await
            .expect("retire handed-off attempt");
        session.outbound_count = 13;
        let attempted = storage.store_session_atomic_with_ingress_delivery(
            session.clone(),
            vec![fixture_unacked(session.stream_id.as_str(), 13)],
            append.clone(),
        );
        tokio::pin!(attempted);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut attempted)
                .await
                .is_err(),
            "stale append must wait for the handoff canonical transaction"
        );
        handoff.commit().await.expect("handoff commit");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), &mut attempted)
                .await
                .expect("stale append resolves")
                .expect("settlement is not an outage"),
            KeyedSnapshotOutcome::ObligationAlreadyResolved
        );
        assert_eq!(
            snapshot(&fixture.db, &session.stream_id).await,
            before,
            "rejected speculative clone cannot replace prior queue/counters"
        );
        assert!(storage
            .get_ingress_append(&append.key)
            .await
            .expect("ledger")
            .is_none());
        assert_eq!(fixture.count("ingress_send_attempts").await, 0);
        assert_eq!(
            pending
                .list(&session.jid.to_bare())
                .await
                .expect("offline custody list")
                .iter()
                .filter(|row| row.id == pending_row.id)
                .count(),
            1
        );
        // A per-resource proof must not suppress a different frozen resource;
        // an aggregate proof does suppress every resource of the obligation.
        let mut sibling_session = fixture_session(&format!("settled-handoff-sibling-{aggregate}"));
        sibling_session.jid = sibling;
        let mut sibling_append = append_for(&sibling_session);
        sibling_append.key = SmIngressAppendKey {
            resource: sibling_session.jid.clone(),
            ..append.key.clone()
        };
        assert_eq!(
            storage
                .store_session_atomic_with_ingress_delivery(sibling_session, vec![], sibling_append)
                .await
                .expect("sibling outcome"),
            if aggregate {
                KeyedSnapshotOutcome::ObligationAlreadyResolved
            } else {
                KeyedSnapshotOutcome::Committed
            }
        );
        // Already counted live frames still retain their independent custody
        // path; this check only suppresses NEW delivery allocations.
        assert_eq!(
            storage
                .store_session_atomic_with_ingress_append(
                    session.clone(),
                    vec![fixture_unacked(session.stream_id.as_str(), 13)],
                    append
                )
                .await
                .expect("accepted frame custody"),
            KeyedSnapshotOutcome::Committed
        );
    }
    drop(pending);
    drop(storage);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_completed_handoff_blocks_stale_detached_append() {
    let fixture = crate::ingress::test_support::IngressFixture::sqlite().await;
    let storage = DatabaseSmPersistence::from_database(fixture.db.clone())
        .await
        .expect("storage");
    completed_handoff_blocks_stale_detached_append(fixture, Box::new(storage)).await;
}
