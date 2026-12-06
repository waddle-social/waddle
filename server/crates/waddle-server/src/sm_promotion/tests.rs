use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use jid::{BareJid, FullJid};
use kameo::actor::{ActorRef, Spawn};
use waddle_xmpp::pending_delivery::storage::{
    InMemoryPendingDeliveryStorage, PendingDeliveryStorage,
};
use waddle_xmpp::pending_delivery::{
    PendingPayload, PendingRow, PendingRowId, QuotaPolicy, SmSessionId,
};
use waddle_xmpp::protocol::session_state::Blocklist;
use waddle_xmpp::registry::{
    ConnectionRegistry, OutboundStanza, RegisterUserResource, UserRegistryActor,
};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
use waddle_xmpp::stream_management::{
    DetachedSession, InMemorySmSessionRegistry, SmSessionRegistry,
};
use waddle_xmpp::Stanza;

use super::{parse_stanza, promote_session_with_custody, TerminalOverflowPromotionDeps};
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::sm_persistence::DatabaseSmPersistence;

fn full(s: &str) -> FullJid {
    s.parse().unwrap()
}

fn bare(s: &str) -> BareJid {
    s.parse().unwrap()
}

fn fixed_occupancy_session() -> waddle_xmpp_core::OccupancySessionGeneration {
    waddle_xmpp_core::OccupancySessionGeneration::from_uuid(
        uuid::Uuid::parse_str("99999999-8888-7777-6666-555555555555").expect("uuid"),
    )
}

fn test_user_registry() -> ActorRef<UserRegistryActor> {
    UserRegistryActor::spawn(UserRegistryActor::new())
}

async fn dual_register(
    registry: &ConnectionRegistry,
    user_registry: &ActorRef<UserRegistryActor>,
    jid: FullJid,
    sender: tokio::sync::mpsc::Sender<OutboundStanza>,
) {
    registry.register(jid.clone(), sender);
    let entry = registry.entry(&jid).expect("just registered on DashMap");
    user_registry
        .ask(RegisterUserResource { jid, entry })
        .await
        .expect("register on actor tree");
}

fn dm_xml(from: &str, to: &str, body: &str) -> String {
    let mut m = xmpp_parsers::message::Message::new(Some(to.parse::<jid::Jid>().unwrap()));
    m.from = Some(from.parse::<jid::Jid>().unwrap());
    m.type_ = xmpp_parsers::message::MessageType::Chat;
    m.bodies
        .insert(xmpp_parsers::message::Lang::new(), body.to_string());
    let element: xmpp_parsers::minidom::Element = m.into();
    let mut buf = Vec::new();
    element.write_to(&mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

fn detached_session_with_unacked(
    stream_id: &str,
    jid: FullJid,
    unacked_xml: Vec<String>,
) -> DetachedSession {
    let now = Utc::now();
    DetachedSession {
        promotion_custody: waddle_xmpp::stream_management::PromotionCaptureCustody::never_claimed(),
        stream_id: stream_id.to_string(),
        user_id: "alice".to_string(),
        jid,
        occupancy_session: fixed_occupancy_session(),
        inbound_count: 0,
        outbound_count: unacked_xml.len() as u32,
        last_acked: 0,
        replay_gap_through: None,
        unacked_stanzas: unacked_xml
            .into_iter()
            .enumerate()
            .map(
                |(i, xml)| waddle_xmpp::stream_management::DetachedUnackedStanza {
                    provenance: Default::default(),
                    ingress_receipts: Vec::new(),
                    sequence: i as u32 + 1,
                    stanza_xml: xml,
                    original_receipt_at: now,
                },
            )
            .collect(),
        max_resume_time: Some(60),
        detached_at: Instant::now(),
        carbons_enabled: false,
        roster_interested: false,
        blocklist_interested: false,
        presence_available: false,
        presence_show: None,
        presence_status: None,
        presence_priority: 0,
        presence_payloads: Vec::new(),
        pending_subscribes_flushed: false,
    }
}

struct FlakyPending {
    inner: InMemoryPendingDeliveryStorage,
    insert_calls: std::sync::atomic::AtomicU32,
    fail_on_call: u32,
}

impl FlakyPending {
    fn failing_on(call: u32) -> Self {
        Self {
            inner: InMemoryPendingDeliveryStorage::unlimited(),
            insert_calls: std::sync::atomic::AtomicU32::new(0),
            fail_on_call: call,
        }
    }
}

#[async_trait::async_trait]
impl PendingDeliveryStorage for FlakyPending {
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
        id: &PendingRowId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.mark_notification_outboxed(id).await
    }

    fn quota_policy(&self) -> QuotaPolicy {
        self.inner.quota_policy()
    }

    async fn insert(
        &self,
        row: PendingRow,
    ) -> Result<
        waddle_xmpp::pending_delivery::InsertOutcome,
        waddle_xmpp::pending_delivery::storage::PendingStorageError,
    > {
        let call = self
            .insert_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if call == self.fail_on_call {
            return Err(
                waddle_xmpp::pending_delivery::storage::PendingStorageError::Other(
                    "transient storage failure".to_string(),
                ),
            );
        }
        self.inner.insert(row).await
    }

    async fn list(
        &self,
        recipient: &BareJid,
    ) -> Result<Vec<PendingRow>, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.list(recipient).await
    }

    async fn claim_for_session(
        &self,
        recipient: &BareJid,
        session: &SmSessionId,
    ) -> Result<Vec<PendingRow>, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.claim_for_session(recipient, session).await
    }

    async fn claim_batch_for_session(
        &self,
        recipient: &BareJid,
        session: &SmSessionId,
        after: Option<&PendingRowId>,
        limit: usize,
    ) -> Result<Vec<PendingRow>, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner
            .claim_batch_for_session(recipient, session, after, limit)
            .await
    }

    async fn delete_claimed(
        &self,
        session: &SmSessionId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.delete_claimed(session).await
    }

    async fn delete_row(
        &self,
        id: &PendingRowId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.delete_row(id).await
    }

    async fn release_claim(
        &self,
        session: &SmSessionId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.release_claim(session).await
    }

    async fn release_row(
        &self,
        id: &PendingRowId,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.release_row(id).await
    }

    async fn record_pushed_at(
        &self,
        id: &PendingRowId,
        sequence: u32,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.record_pushed_at(id, sequence).await
    }

    async fn delete_acked_in_window(
        &self,
        session: &SmSessionId,
        from_exclusive: u32,
        to_inclusive: u32,
        authority: waddle_xmpp::pending_delivery::storage::PendingAckAuthority<'_>,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner
            .delete_acked_in_window(session, from_exclusive, to_inclusive, authority)
            .await
    }

    async fn list_orphaned_claims(
        &self,
        live_sessions: &[SmSessionId],
        claimed_before_ms: i64,
    ) -> Result<
        Vec<(PendingRowId, SmSessionId)>,
        waddle_xmpp::pending_delivery::storage::PendingStorageError,
    > {
        self.inner
            .list_orphaned_claims(live_sessions, claimed_before_ms)
            .await
    }

    async fn count(
        &self,
        recipient: &BareJid,
    ) -> Result<u32, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.count(recipient).await
    }

    async fn delete_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.delete_older_than(cutoff).await
    }

    async fn scrub_for_tombstone(
        &self,
        target: &waddle_xmpp::tombstone::TombstoneTarget,
    ) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
        self.inner.scrub_for_tombstone(target).await
    }
}

struct ReceiptCompletionFixture {
    _directory: tempfile::TempDir,
    source: Arc<DatabaseSmPersistence>,
    registry: Arc<InMemorySmSessionRegistry>,
    pending: Arc<DatabasePendingDeliveryStorage>,
    stream: SmSessionId,
}

impl ReceiptCompletionFixture {
    async fn new(stream: &str) -> Self {
        let directory = tempfile::tempdir().expect("independent portable databases");
        let source_url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("sm.db").display()
        );
        let pending_url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("pending.db").display()
        );
        let source = Arc::new(
            DatabaseSmPersistence::open(Some(&source_url))
                .await
                .expect("canonical SM database"),
        );
        let registry =
            Arc::new(InMemorySmSessionRegistry::with_capacity(1).with_persistence(source.clone()));
        let pending = Arc::new(
            DatabasePendingDeliveryStorage::open(Some(&pending_url), QuotaPolicy::Unlimited)
                .await
                .expect("portable pending database"),
        );
        let xml = dm_xml(
            "bob@example.com/web",
            "alice@example.com",
            "interrupted portable handoff",
        );
        let message = xmpp_parsers::message::Message::try_from(
            xml.parse::<xmpp_parsers::minidom::Element>()
                .expect("message XML"),
        )
        .expect("peer message");
        let mut session =
            detached_session_with_unacked(stream, full("alice@example.com/phone"), vec![xml]);
        session.max_resume_time = Some(0);
        session.detached_at = Instant::now() - std::time::Duration::from_secs(30);
        let received_at = session.unacked_stanzas[0].original_receipt_at;
        assert!(registry
            .store_session(session)
            .await
            .expect("store expired typed source")
            .is_empty());
        // Simulate interruption after the independent pending commit but before
        // SM source retirement. Every completion path must settle this receipt.
        assert_eq!(
            pending
                .insert_fenced_and_prune_unacked(
                    PendingRow {
                        id: PendingRowId::fresh(),
                        recipient: bare("alice@example.com"),
                        original_receipt_at: received_at,
                        payload: PendingPayload::Transient(Box::new(message)),
                        flushed_in_session: None,
                        outbound_sequence: None,
                    },
                    stream,
                    1
                )
                .await
                .expect("commit portable handoff"),
            waddle_xmpp::pending_delivery::InsertOutcome::Inserted
        );
        let stream = SmSessionId::new(stream);
        assert!(source
            .get_session(&stream)
            .await
            .expect("canonical source")
            .is_some());
        assert_eq!(
            pending
                .promotion_receipt_sources_before(i64::MAX, None, 8)
                .await
                .expect("receipt exists before completion"),
            vec![stream.clone()]
        );
        Self {
            _directory: directory,
            source,
            registry,
            pending,
            stream,
        }
    }

    async fn assert_confirmed(&self) {
        assert!(self
            .source
            .get_session(&self.stream)
            .await
            .expect("canonical confirmation")
            .is_none());
        assert!(self
            .source
            .list_unacked(&self.stream)
            .await
            .expect("canonical replay retirement")
            .is_empty());
        let rows = self
            .pending
            .list(&bare("alice@example.com"))
            .await
            .expect("pending custody retained");
        assert_eq!(
            rows.len(),
            1,
            "retry must not duplicate the accepted handoff"
        );
        let PendingPayload::Transient(message) = &rows[0].payload else {
            panic!("peer message remains transient");
        };
        assert_eq!(
            message
                .bodies
                .get(&xmpp_parsers::message::Lang::new())
                .map(String::as_str),
            Some("interrupted portable handoff")
        );
        assert!(self
            .pending
            .promotion_receipt_sources_before(i64::MAX, None, 8)
            .await
            .expect("receipts deleted by real completion")
            .is_empty());
    }
}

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
