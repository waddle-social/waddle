use std::sync::Arc;

use chrono::Utc;
use waddle_sm::test_support::{
    bare, detached_session_with_unacked, dm_xml, dual_register, full, test_user_registry,
    FlakyPending, ReceiptCompletionFixture,
};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::QuotaPolicy;
use waddle_xmpp::protocol::session_state::Blocklist;
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::Stanza;

use super::{parse_stanza, promote_session_with_custody, TerminalOverflowPromotionDeps};

async fn run_test_shutdown_drain(state: Arc<crate::server::routes::websocket::WebSocketState>) {
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(4),
        crate::server::session_janitors::run_graceful_shutdown_drain(
            state,
            stop,
            Arc::new(tokio::sync::Notify::new()),
            tokio_util::sync::CancellationToken::new(),
            crate::shutdown_deadline::ShutdownDeadline::new(
                crate::shutdown_deadline::ShutdownBudget::new(std::time::Duration::from_secs(8)),
            ),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ),
    )
    .await
    .expect("a failing promotion must not spin until the shutdown deadline");
}

#[tokio::test]
async fn shutdown_retries_transient_storage_failure_before_confirming() {
    use crate::server::routes::websocket::tests::create_test_websocket_state_with_sm_registry_and_pending_storage;
    use waddle_xmpp::stream_management::persistence::{
        InMemorySmPersistence, SmPersistenceStorage,
    };
    use waddle_xmpp::stream_management::{InMemorySmSessionRegistry, SmSessionRegistry};
    let persistence = Arc::new(InMemorySmPersistence::new());
    let registry = Arc::new(InMemorySmSessionRegistry::new().with_persistence(persistence.clone()));
    let storage = Arc::new(FlakyPending::failing_on(1));
    let stream = waddle_xmpp::pending_delivery::SmSessionId::new("shutdown-transient-backend");
    registry
        .store_session(detached_session_with_unacked(
            stream.as_str(),
            full("alice@example.com/phone"),
            vec![dm_xml(
                "bob@example.com/web",
                "alice@example.com",
                "retry during shutdown",
            )],
        ))
        .await
        .unwrap();
    let state =
        create_test_websocket_state_with_sm_registry_and_pending_storage(registry, storage.clone())
            .await;
    run_test_shutdown_drain(state).await;
    assert_eq!(
        storage
            .insert_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert!(persistence.get_session(&stream).await.unwrap().is_none());
    assert_eq!(storage.count(&bare("alice@example.com")).await.unwrap(), 1);
}

/// Custody recovery does not depend on the original ingress decision, stream
/// enrollment, or even a surviving SM session. This is the resume-crash and
/// quarantine recovery seam: the accepted payload outlives all replay caches.
#[tokio::test]
async fn ingress_custody_recovers_after_session_deletion_and_restart() {
    use waddle_xmpp::stream_management::persistence::{
        IngressCustodyDisposition, SmPersistenceStorage,
    };
    use waddle_xmpp::stream_management::{InMemorySmSessionRegistry, SmSessionRegistry};
    let fixture = crate::ingress::test_support::IngressFixture::sqlite().await;
    let persistence = Arc::new(
        crate::sm_persistence::DatabaseSmPersistence::open(Some(fixture.db.database_url()))
            .await
            .expect("open custody persistence"),
    );
    let original = Arc::new(InMemorySmSessionRegistry::new().with_persistence(persistence.clone()));
    let resource = full("alice@example.com/vanished");
    let stream = waddle_xmpp::pending_delivery::SmSessionId::new("custody-restart");
    original
        .store_session(detached_session_with_unacked(
            stream.as_str(),
            resource.clone(),
            vec![],
        ))
        .await
        .expect("store detached custody session");
    let mut message = xmpp_parsers::message::Message::new(Some(resource.clone().into()));
    message.from = Some(bare("bob@example.com").into());
    message.type_ = xmpp_parsers::message::MessageType::Chat;
    message.bodies.insert(
        xmpp_parsers::message::Lang(String::new()),
        "durable custody".to_owned(),
    );
    let key = committed_custody_key(&fixture, resource).await;
    let received_at = Utc::now() - chrono::Duration::minutes(5);
    original
        .record_keyed_stanza_for_detached_bound_resource(
            &key.resource,
            &Stanza::Message(message),
            received_at,
            key.clone(),
        )
        .await
        .expect("record detached stanza custody");
    let restarted =
        Arc::new(InMemorySmSessionRegistry::new().with_persistence(persistence.clone()));
    let pending: Arc<dyn PendingDeliveryStorage> = Arc::new(
        crate::pending_delivery::DatabasePendingDeliveryStorage::open(
            Some(fixture.db.database_url()),
            QuotaPolicy::CountCap { max_rows: 10 },
        )
        .await
        .expect("open pending delivery storage"),
    );
    let state = crate::server::routes::websocket::tests::create_test_websocket_state_with_sm_registry_and_pending_storage(restarted, pending).await;
    assert!(crate::server::session_janitors::run_ingress_custody_sweep(&state, &mut None).await);
    assert!(
        state
            .deps
            .protocol
            .pending_delivery_storage
            .list(&bare("alice@example.com"))
            .await
            .expect("list pending deliveries before session deletion")
            .is_empty(),
        "persisted resumable session remains responsible"
    );
    persistence
        .delete_session(&stream)
        .await
        .expect("delete original custody session");
    let (sender, _receiver) = tokio::sync::mpsc::channel(4);
    state
        .deps
        .protocol
        .connection_registry
        .register(key.resource.clone(), sender);
    state
        .deps
        .protocol
        .connection_registry
        .set_sm_stream_id(&key.resource, Some(stream.clone()));
    assert!(crate::server::session_janitors::run_ingress_custody_sweep(&state, &mut None).await);
    assert_eq!(
        persistence
            .get_ingress_append(&key)
            .await
            .expect("read active stream custody")
            .expect("active stream custody exists")
            .disposition,
        IngressCustodyDisposition::Pending,
        "published active stream protects custody even without detached snapshot"
    );
    assert!(state
        .deps
        .protocol
        .pending_delivery_storage
        .list(&bare("alice@example.com"))
        .await
        .expect("list pending deliveries while stream is active")
        .is_empty());
    state
        .deps
        .protocol
        .connection_registry
        .unregister(&key.resource);
    assert!(crate::server::session_janitors::run_ingress_custody_sweep(&state, &mut None).await);
    let rows = state
        .deps
        .protocol
        .pending_delivery_storage
        .list(&bare("alice@example.com"))
        .await
        .expect("list promoted orphan custody");
    assert_eq!(
        rows.len(),
        1,
        "orphan custody must reach durable offline storage"
    );
    assert_eq!(
        rows[0].original_receipt_at.timestamp_millis(),
        received_at.timestamp_millis()
    );
    assert_eq!(
        persistence
            .get_ingress_append(&key)
            .await
            .expect("read promoted orphan custody")
            .expect("promoted orphan custody exists")
            .disposition,
        IngressCustodyDisposition::Promoted
    );
    assert!(crate::server::session_janitors::run_ingress_custody_sweep(&state, &mut None).await);
    assert_eq!(
        state
            .deps
            .protocol
            .pending_delivery_storage
            .list(&bare("alice@example.com"))
            .await
            .expect("list pending deliveries after repeated custody sweep")
            .len(),
        1,
        "completed custody must not replay twice"
    );
}

#[tokio::test]
async fn ordinary_sm_promotion_completes_independent_ingress_custody() {
    use waddle_xmpp::stream_management::persistence::{
        IngressCustodyDisposition, SmPersistenceStorage,
    };
    use waddle_xmpp::stream_management::{InMemorySmSessionRegistry, SmSessionRegistry};
    let fixture = crate::ingress::test_support::IngressFixture::sqlite().await;
    let persistence = Arc::new(
        crate::sm_persistence::DatabaseSmPersistence::open(Some(fixture.db.database_url()))
            .await
            .expect("open custody persistence"),
    );
    let sm_registry =
        Arc::new(InMemorySmSessionRegistry::new().with_persistence(persistence.clone()));
    let resource = full("alice@example.com/phone");
    sm_registry
        .store_session(detached_session_with_unacked(
            "ordinary-custody",
            resource.clone(),
            vec![],
        ))
        .await
        .expect("store detached promotion session");
    let key = committed_custody_key(&fixture, resource).await;
    let stanza = parse_stanza(&dm_xml(
        "bob@example.com/offline",
        "alice@example.com",
        "only once",
    ))
    .expect("parse promotion test stanza");
    sm_registry
        .record_keyed_stanza_for_detached_bound_resource(
            &key.resource,
            &stanza,
            Utc::now(),
            key.clone(),
        )
        .await
        .expect("record detached stanza custody");
    let session = sm_registry
        .drain_all_for_shutdown()
        .await
        .expect("drain detached session for promotion")
        .sessions
        .pop()
        .expect("detached promotion session exists");
    let pending: Arc<dyn PendingDeliveryStorage> = Arc::new(
        crate::pending_delivery::DatabasePendingDeliveryStorage::open(
            Some(fixture.db.database_url()),
            QuotaPolicy::CountCap { max_rows: 10 },
        )
        .await
        .expect("open pending delivery storage"),
    );
    let live_registry = ConnectionRegistry::new();
    let live_users = test_user_registry();
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    dual_register(&live_registry, &live_users, key.resource.clone(), sender).await;
    live_registry.update_presence(&key.resource, true, 1);
    let deps = TerminalOverflowPromotionDeps {
        sm_registry: &sm_registry,
        registry: &live_registry,
        user_registry: &live_users,
        pending_storage: &pending,
        blocklist: &Blocklist::empty(),
        server_domain: "example.com",
        recent_tombstones: &[],
        allow_unfenced_effects: true,
    };
    let summary = promote_session_with_custody(&session, deps).await;
    assert_eq!(summary.queued, 1);
    assert!(!summary.has_storage_failure());
    assert_eq!(
        receiver.len(),
        0,
        "custody promotion commits durable storage before any socket enqueue"
    );
    assert_eq!(
        pending
            .list(&bare("alice@example.com"))
            .await
            .expect("list promoted pending deliveries")
            .len(),
        1
    );
    let custody = persistence
        .get_ingress_append(&key)
        .await
        .expect("read promoted custody")
        .expect("promoted custody exists");
    assert_eq!(custody.disposition, IngressCustodyDisposition::Promoted);
    drop(receiver); // A socket crash cannot remove the durable pending row.
    let retry = promote_session_with_custody(&session, deps).await;
    assert_eq!(retry.not_promotable, 1);
    assert!(!retry.has_storage_failure());
    assert_eq!(
        pending
            .list(&bare("alice@example.com"))
            .await
            .expect("list pending deliveries after promotion retry")
            .len(),
        1,
        "committed custody retry must not insert again"
    );
}

async fn committed_custody_key(
    fixture: &crate::ingress::test_support::IngressFixture,
    resource: jid::FullJid,
) -> waddle_xmpp::stream_management::SmIngressAppendKey {
    use waddle_xmpp::ingress::{
        DigestContext, DigestInput, EffectMessageIdentity, IngressEffectIntent, NormalizedTarget,
    };
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: resource.to_bare(),
        fanout: vec![resource.clone()],
        route_identity: EffectMessageIdentity::capture_ordinal(0),
    };
    let mut submission = fixture.submission(None, "durable custody");
    submission.target = NormalizedTarget::Bare(resource.to_bare());
    submission.plan.sanitized_message.to = Some(resource.to_bare().into());
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![fixture.principal.bare_jid().clone()],
            stanza_lang: None,
        },
    )
    .expect("canonical custody digest");
    submission.plan.intents = vec![intent.clone()];
    let decision = crate::ingress::commit::commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("canonical custody message");
    let receipt = crate::ingress::receipt_key(&intent).expect("custody receipt");
    waddle_xmpp::stream_management::SmIngressAppendKey {
        message_key: decision.message_key.expect("canonical custody key"),
        kind: waddle_xmpp::stream_management::SmIngressReceiptKind::from_storage(
            receipt.kind.to_storage(),
        ),
        semantic_identity_hash: receipt.semantic_identity_hash,
        resource,
    }
}

#[tokio::test]
async fn graceful_shutdown_completion_deletes_portable_receipts() {
    let fixture = ReceiptCompletionFixture::new("receipt-shutdown").await;
    let state = crate::server::routes::websocket::tests::create_test_websocket_state_with_sm_registry_and_pending_storage(fixture.registry.clone(), fixture.pending.clone()).await;
    run_test_shutdown_drain(state).await;
    fixture.assert_confirmed().await;
}
