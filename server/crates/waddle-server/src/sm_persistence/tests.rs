use super::KeyedSnapshotOutcome;
use super::{
    schema, Arc, DatabaseSmPersistence, DateTime, FullJid, IngressCustodyDisposition,
    PersistedIngressAppend, PersistedSession, PersistedUnackedStanza, PromotionAppendOutcome, Show,
    SmAckWindow, SmPersistenceError, SmPersistenceStorage, SmSessionId, Stanza, Utc,
};

use chrono::TimeZone;
use std::time::Duration;
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, PrincipalAuthEpoch,
};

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

fn fixture_principal() -> AuthenticatedPrincipalRef {
    AuthenticatedPrincipalRef::new(
        "alice@example.com".parse().expect("valid bare JID"),
        AuthContextId::new(uuid::Uuid::new_v4()),
        AuthContextVersion::INITIAL,
        PrincipalAuthEpoch::INITIAL,
    )
}

#[tokio::test]
async fn file_sqlite_sm_owner_schema_bootstraps_before_live_storage() {
    let directory = tempfile::tempdir().expect("SM owner fixture directory");
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("sm-owner.db").display()
    );
    let mut config = crate::db::DatabaseConfig::new(crate::db::DatabaseDriver::Sqlite, url);
    config.pool_size = 1;
    let db = crate::db::Database::from_config("sm-owner", &config)
        .await
        .expect("opened SQLite database");
    super::bootstrap_portable_sm_owner_schema(&db)
        .await
        .expect("owner bootstrap without a live SM object");
    let guard = db.guard().await.expect("owner connection");
    guard
        .execute("DROP TABLE sm_acknowledged_windows", ())
        .await
        .expect("simulate interruption after earlier tables committed");
    drop(guard);
    super::bootstrap_portable_sm_owner_schema(&db)
        .await
        .expect("owner retry completes partial schema");
    drop(db);

    let reopened = crate::db::Database::from_config("sm-owner-reopened", &config)
        .await
        .expect("reopen file SQLite database");
    super::bootstrap_portable_sm_owner_schema(&reopened)
        .await
        .expect("repeated owner bootstrap after restart");
    let guard = reopened.guard().await.expect("reopened connection");
    let mut rows = guard
        .query(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN \
             ('sm_sessions', 'sm_unacked', 'sm_acknowledged_windows', 'sm_ingress_appends')",
            (),
        )
        .await
        .expect("inspect completed schema");
    let row = rows.next().await.expect("schema query").expect("count row");
    let count: i64 = row.get(0).expect("table count");
    assert_eq!(count, 4);
    drop(rows);
    drop(guard);
    DatabaseSmPersistence::from_database(reopened)
        .await
        .expect("live storage attaches with current owner path");
}

/// #1803: the resource-presence probe asks about ONE full JID, per
/// roster-absent occupant and on every cluster peer, inside a bounded fan-out
/// budget. The backend must answer with an exact predicate — a same-bare-JID
/// sibling resource and another user's session are both non-answers — and the
/// registry probe on top of it must read the result as Present/Absent.
async fn full_jid_scoped_listing(storage: DatabaseSmPersistence, tag: &str) {
    let target = full(&format!("scoped{tag}@example.com/web"));
    let sibling = full(&format!("scoped{tag}@example.com/phone"));
    let stranger = full(&format!("other{tag}@example.com/web"));
    let unknown_resource = full(&format!("scoped{tag}@example.com/tablet"));
    let rows = [
        (format!("scoped-target-{tag}"), &target),
        (format!("scoped-sibling-{tag}"), &sibling),
        (format!("scoped-stranger-{tag}"), &stranger),
    ];
    for (stream_id, jid) in &rows {
        let mut session = fixture_session(stream_id);
        session.user_id = jid.to_bare().to_string();
        session.jid = (*jid).clone();
        // The probe's resumability window is evaluated against wall-clock now.
        session.detached_at = Utc::now();
        storage
            .upsert_session(session)
            .await
            .expect("persist session");
    }

    let listed = storage
        .list_sessions_for_full_jid(&target)
        .await
        .expect("scoped listing");
    assert_eq!(
        listed
            .iter()
            .map(|row| row.stream_id.as_str().to_string())
            .collect::<Vec<_>>(),
        vec![format!("scoped-target-{tag}")],
        "only the exact full JID's row is returned"
    );
    assert_eq!(listed[0].jid, target);
    assert!(
        storage
            .list_sessions_for_full_jid(&unknown_resource)
            .await
            .expect("scoped listing for an unknown resource")
            .is_empty(),
        "a sibling resource's row is not this resource's session"
    );

    let registry = waddle_xmpp::stream_management::InMemorySmSessionRegistry::new()
        .with_persistence(Arc::new(storage.clone()));
    assert_eq!(
        registry.probe_resumable_session_for_full_jid(&target).await,
        waddle_xmpp::stream_management::ResumableSessionProbe::Present
    );
    assert_eq!(
        registry
            .probe_resumable_session_for_full_jid(&unknown_resource)
            .await,
        waddle_xmpp::stream_management::ResumableSessionProbe::Absent
    );

    for (stream_id, _) in &rows {
        storage
            .delete_session(&SmSessionId::new(stream_id))
            .await
            .expect("clean up scoped listing rows");
    }
}

#[path = "ingress_receipt_tests.rs"]
mod ingress_receipt_tests;

#[path = "ingress_append_tests.rs"]
mod ingress_append_tests;

async fn promotion_append_outcomes(storage: &dyn SmPersistenceStorage, stream: &str) {
    let mut inventory = fixture_session(stream);
    inventory.max_resume_time = Some(0);
    inventory.max_resume_duration = Duration::ZERO;
    storage.upsert_session(inventory).await.expect("inventory");
    let stanza = fixture_unacked(stream, 13);
    assert_eq!(
        storage
            .append_promotion_stanza(stanza.clone())
            .await
            .expect("append"),
        PromotionAppendOutcome::Appended
    );
    assert_eq!(
        storage
            .append_promotion_stanza(stanza.clone())
            .await
            .expect("retry"),
        PromotionAppendOutcome::AlreadyRecorded
    );
    let mut conflict = stanza.clone();
    conflict.original_receipt_at += chrono::Duration::milliseconds(1);
    assert!(matches!(
        storage.append_promotion_stanza(conflict).await,
        Err(SmPersistenceError::PromotionSequenceConflict { sequence: 13, .. })
    ));
    let mut wrong_payload = fixture_unacked(stream, 99);
    wrong_payload.sequence = 13;
    assert!(matches!(
        storage.append_promotion_stanza(wrong_payload).await,
        Err(SmPersistenceError::PromotionSequenceConflict { sequence: 13, .. })
    ));
    storage
        .delete_unacked(&stanza.stream_id, &[13])
        .await
        .expect("retire payload");
    assert_eq!(
        storage
            .append_promotion_stanza(stanza.clone())
            .await
            .expect("retired retry"),
        PromotionAppendOutcome::Retired
    );
    // Model a malformed queue with a row ahead of the source watermark. An
    // INSERT DO NOTHING must not turn this inconsistent allocation into success.
    let ahead = fixture_unacked(stream, 14);
    storage
        .append_unacked(ahead.clone())
        .await
        .expect("seed inconsistent row");
    assert!(matches!(
        storage.append_promotion_stanza(ahead).await,
        Err(SmPersistenceError::PromotionSequenceConflict { sequence: 14, .. })
    ));
    assert_eq!(
        storage
            .get_session(&stanza.stream_id)
            .await
            .expect("header")
            .expect("source")
            .outbound_count,
        13
    );
    let rows = storage
        .list_unacked(&stanza.stream_id)
        .await
        .expect("queue unchanged");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sequence, 14);
    storage
        .delete_session(&stanza.stream_id)
        .await
        .expect("cleanup");
}

#[tokio::test]
async fn memory_promotion_append_distinguishes_retries_retirement_and_conflicts() {
    let storage = waddle_xmpp::stream_management::persistence::InMemorySmPersistence::new();
    promotion_append_outcomes(&storage, "memory-promotion-outcomes").await;
}

fn expiry_ingress_append(entry: &PersistedUnackedStanza) -> PersistedIngressAppend {
    PersistedIngressAppend {
        key: waddle_xmpp::stream_management::SmIngressAppendKey {
            message_key: waddle_xmpp::ingress::MessageKey::new(),
            kind: waddle_xmpp::stream_management::SmIngressReceiptKind::from_storage(3),
            semantic_identity_hash: [7; 32],
            resource: full("alice@example.com/web"),
        },
        accepting_stream: entry.stream_id.clone(),
        sequence: entry.sequence,
        appended_at: entry.original_receipt_at,
        payload: entry.stanza.as_ref().clone(),
        original_receipt_at: entry.original_receipt_at,
        disposition: IngressCustodyDisposition::Pending,
    }
}

async fn assert_ack_journal_custody(storage: &dyn SmPersistenceStorage, name: &str) {
    use waddle_xmpp::stream_management::persistence::SmClaimFence;
    let fence = SmClaimFence::new(
        waddle_xmpp::ownership::NodeIdentity::new("ack-node", "ack-incarnation"),
        waddle_xmpp::ownership::ClaimEpoch(1),
    );
    let mut session = fixture_session(name);
    session.last_acked = u32::MAX - 1;
    session.outbound_count = 1;
    let stream = session.stream_id.clone();
    storage
        .store_session_atomic(
            session,
            vec![
                fixture_unacked(name, u32::MAX),
                fixture_unacked(name, 0),
                fixture_unacked(name, 1),
            ],
        )
        .await
        .expect("seed wrapping source");
    assert!(
        storage
            .pending_claim_protected_streams()
            .await
            .unwrap()
            .contains(&stream),
        "canonical source without ACK proof is protected"
    );
    storage
        .acknowledge_claimed_session(&stream, 0, &fence, None)
        .await
        .expect("commit ACK and journal");
    let expected = SmAckWindow {
        from_exclusive: u32::MAX - 1,
        to_inclusive: 0,
    };
    assert_eq!(
        storage.pending_acknowledgements(&stream).await.unwrap(),
        vec![expected]
    );
    assert!(storage
        .pending_claim_protected_streams()
        .await
        .unwrap()
        .contains(&stream));
    let source = storage.get_session(&stream).await.unwrap().unwrap();
    assert_eq!(source.last_acked, 0);
    assert_eq!(source.max_resume_time, Some(60));
    assert_eq!(source.max_resume_duration, Duration::from_secs(60));
    assert_eq!(
        storage
            .list_unacked(&stream)
            .await
            .unwrap()
            .iter()
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        vec![1]
    );
    storage
        .acknowledge_claimed_session(&stream, 0, &fence, None)
        .await
        .expect("no-op retry");
    assert_eq!(
        storage.pending_acknowledgements(&stream).await.unwrap(),
        vec![expected]
    );
    assert!(
        storage.delete_session(&stream).await.is_err(),
        "pending settlement blocks source deletion"
    );
    storage
        .confirm_acknowledgement(
            &stream,
            SmAckWindow {
                from_exclusive: 0,
                to_inclusive: 1,
            },
            &fence,
            None,
        )
        .await
        .expect("unrelated confirmation is idempotent");
    assert_eq!(
        storage.pending_acknowledgements(&stream).await.unwrap(),
        vec![expected]
    );
    assert!(storage.delete_session(&stream).await.is_err());
    assert_eq!(storage.list_unacked(&stream).await.unwrap().len(), 1);
    for _ in 0..2 {
        storage
            .confirm_acknowledgement(&stream, expected, &fence, None)
            .await
            .expect("retry exact confirmation");
    }
    assert!(storage
        .pending_acknowledgements(&stream)
        .await
        .unwrap()
        .is_empty());
    assert!(
        storage
            .pending_claim_protected_streams()
            .await
            .unwrap()
            .contains(&stream),
        "settled canonical source remains protected"
    );
    storage
        .delete_session(&stream)
        .await
        .expect("settled source may be deleted");
    assert!(!storage
        .pending_claim_protected_streams()
        .await
        .unwrap()
        .contains(&stream));
}

#[path = "incremental_tests.rs"]
mod incremental_tests;
