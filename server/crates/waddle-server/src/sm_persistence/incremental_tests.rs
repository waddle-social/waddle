//! Incremental detached writes preserve the durable detach envelope.

use super::{
    fixed_time, fixture_principal, fixture_session, fixture_unacked, DatabaseSmPersistence,
    Duration, IngressCustodyDisposition, KeyedSnapshotOutcome, PersistedIngressAppend,
    PersistedSession, PersistedUnackedStanza, SmPersistenceStorage,
};
use waddle_xmpp::stream_management::persistence::PersistedDetachedAppend;

async fn assert_first_detach_timestamp_survives_refresh(storage: &dyn SmPersistenceStorage) {
    let mut session = fixture_session("stable-first-detach");
    storage
        .store_session_atomic_with_principal(&fixture_principal(), session.clone(), Vec::new())
        .await
        .expect("initial detach");
    let first = storage
        .get_session(&session.stream_id)
        .await
        .expect("load initial detach")
        .expect("initial source")
        .detached_at;
    session.detached_at += chrono::Duration::seconds(30);
    session.outbound_count += 1;
    storage
        .upsert_session(session.clone())
        .await
        .expect("upsert existing source");
    assert_eq!(
        storage
            .get_session(&session.stream_id)
            .await
            .expect("load upsert")
            .expect("source")
            .detached_at,
        first
    );
    storage
        .store_session_atomic(session.clone(), Vec::new())
        .await
        .expect("refresh snapshot");
    assert_eq!(
        storage
            .get_session(&session.stream_id)
            .await
            .expect("load snapshot")
            .expect("source")
            .detached_at,
        first
    );
    storage
        .store_session_atomic_with_principal(&fixture_principal(), session.clone(), Vec::new())
        .await
        .expect("refresh principal snapshot");
    assert_eq!(
        storage
            .get_session(&session.stream_id)
            .await
            .expect("load principal snapshot")
            .expect("source")
            .detached_at,
        first
    );
    let entry = fixture_unacked(session.stream_id.as_str(), session.outbound_count);
    let proof = append_proof(&session, &entry);
    storage
        .store_session_atomic_with_ingress_append(session.clone(), vec![entry], proof)
        .await
        .expect("refresh keyed snapshot");
    assert_eq!(
        storage
            .get_session(&session.stream_id)
            .await
            .expect("load keyed snapshot")
            .expect("source")
            .detached_at,
        first
    );
    assert!(storage
        .list_expired_sessions(first + chrono::Duration::seconds(61))
        .await
        .expect("expiry scan")
        .iter()
        .any(|expired| expired.stream_id == session.stream_id));
}

#[tokio::test]
async fn first_detach_timestamp_survives_all_memory_snapshot_refreshes() {
    assert_first_detach_timestamp_survives_refresh(
        &waddle_xmpp::stream_management::persistence::InMemorySmPersistence::new(),
    )
    .await;
}

fn append_proof(
    session: &PersistedSession,
    stanza: &PersistedUnackedStanza,
) -> PersistedIngressAppend {
    PersistedIngressAppend {
        key: waddle_xmpp::stream_management::SmIngressAppendKey {
            message_key: waddle_xmpp::ingress::MessageKey::new(),
            kind: waddle_xmpp::stream_management::SmIngressReceiptKind::from_storage(3),
            semantic_identity_hash: [7; 32],
            resource: session.jid.clone(),
        },
        accepting_stream: session.stream_id.clone(),
        sequence: stanza.sequence,
        appended_at: fixed_time(),
        payload: stanza.stanza.as_ref().clone(),
        original_receipt_at: stanza.original_receipt_at,
        disposition: IngressCustodyDisposition::Pending,
    }
}

async fn seed_rollback_source(storage: &DatabaseSmPersistence, stream: &str) -> PersistedSession {
    let mut session = fixture_session(stream);
    session.outbound_count = 2;
    session.last_acked = 0;
    session.replay_gap_through = None;
    storage
        .store_session_atomic_with_principal(
            &fixture_principal(),
            session.clone(),
            vec![fixture_unacked(stream, 1), fixture_unacked(stream, 2)],
        )
        .await
        .expect("initial source");
    session
}
