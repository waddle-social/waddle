//! Shared test fixtures for stream management persistence and promotion tests.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use jid::{BareJid, FullJid, Jid};
use kameo::actor::{ActorRef, Spawn};
use waddle_db::{Database, Value};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::pending_delivery::storage::{
    InMemoryPendingDeliveryStorage, PendingAckAuthority, PendingDeliveryStorage,
    PendingNotificationCustodyMode, PendingNotificationRecoveryOrdinal,
    PendingNotificationRecoveryRow, PendingStorageError,
};
use waddle_xmpp::pending_delivery::{
    InsertOutcome, PendingPayload, PendingRow, PendingRowId, QuotaPolicy, SmSessionId,
};
use waddle_xmpp::registry::{
    ConnectionRegistry, OutboundStanza, RegisterUserResource, UserRegistryActor,
};
use waddle_xmpp::stream_management::persistence::{
    IngressCustodyDisposition, PersistedIngressAppend, PersistedSession, PersistedUnackedStanza,
    SmPersistenceStorage,
};
use waddle_xmpp::stream_management::{
    DetachedSession, DetachedUnackedStanza, InMemorySmSessionRegistry, PromotionCaptureCustody,
    SmIngressAppendKey, SmIngressReceiptKind, SmSessionRegistry,
};
use waddle_xmpp::tombstone::TombstoneTarget;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::minidom::Element;
use xmpp_parsers::presence::Show;

use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::sm_persistence::DatabaseSmPersistence;

pub fn full(s: &str) -> FullJid {
    s.parse().unwrap()
}

pub fn bare(s: &str) -> BareJid {
    s.parse().unwrap()
}

pub fn fixed_occupancy_session() -> OccupancySessionGeneration {
    OccupancySessionGeneration::from_uuid(
        uuid::Uuid::parse_str("99999999-8888-7777-6666-555555555555").expect("uuid"),
    )
}

/// A fresh, empty actor-authoritative registry for promotion tests. Tests
/// that need a live resource register it through this actor directly.
pub fn test_user_registry() -> ActorRef<UserRegistryActor> {
    UserRegistryActor::spawn(UserRegistryActor::new())
}

/// Register `jid` on both the DashMap [`ConnectionRegistry`] and the
/// actor-authoritative [`UserRegistryActor`], sharing the same entry.
pub async fn dual_register(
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

pub fn dm_xml(from: &str, to: &str, body: &str) -> String {
    let mut m = Message::new(Some(to.parse::<Jid>().unwrap()));
    m.from = Some(from.parse::<Jid>().unwrap());
    m.type_ = MessageType::Chat;
    m.bodies.insert(Lang::new(), body.to_string());
    let element: Element = m.into();
    let mut buf = Vec::new();
    element.write_to(&mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

pub fn detached_session_with_unacked(
    stream_id: &str,
    jid: FullJid,
    unacked_xml: Vec<String>,
) -> DetachedSession {
    let now = Utc::now();
    DetachedSession {
        promotion_custody: PromotionCaptureCustody::never_claimed(),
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
            .map(|(i, xml)| DetachedUnackedStanza {
                provenance: Default::default(),
                ingress_receipts: Vec::new(),
                sequence: i as u32 + 1,
                stanza_xml: xml,
                original_receipt_at: now,
            })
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

/// Fault-injecting pending storage backed by real in-memory rows. Tests
/// choose a single insert failure, a persistent outage, or quota rejection
/// followed by recovered capacity.
pub struct FlakyPending {
    pub inner: InMemoryPendingDeliveryStorage,
    pub armed: AtomicBool,
    pub insert_calls: AtomicU32,
    pub fail_on_call: Option<u32>,
    pub quota_on_failure: bool,
}

impl FlakyPending {
    pub fn failing_on(call: u32) -> Self {
        Self {
            inner: InMemoryPendingDeliveryStorage::unlimited(),
            armed: AtomicBool::new(true),
            insert_calls: AtomicU32::new(0),
            fail_on_call: Some(call),
            quota_on_failure: false,
        }
    }

    pub fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl PendingDeliveryStorage for FlakyPending {
    async fn notification_recovery_high_water(
        &self,
    ) -> Result<Option<PendingNotificationRecoveryOrdinal>, PendingStorageError> {
        self.inner.notification_recovery_high_water().await
    }

    async fn list_unoutboxed_archived_after(
        &self,
        after: Option<PendingNotificationRecoveryOrdinal>,
        through: Option<PendingNotificationRecoveryOrdinal>,
        limit: usize,
    ) -> Result<Vec<PendingNotificationRecoveryRow>, PendingStorageError> {
        self.inner
            .list_unoutboxed_archived_after(after, through, limit)
            .await
    }

    fn notification_custody_mode(&self) -> PendingNotificationCustodyMode {
        self.inner.notification_custody_mode()
    }

    async fn mark_notification_outboxed(
        &self,
        id: &PendingRowId,
    ) -> Result<u64, PendingStorageError> {
        self.inner.mark_notification_outboxed(id).await
    }

    fn quota_policy(&self) -> QuotaPolicy {
        self.inner.quota_policy()
    }

    async fn insert(&self, row: PendingRow) -> Result<InsertOutcome, PendingStorageError> {
        if self.quota_on_failure
            && matches!(&row.payload, PendingPayload::Transient(message)
                if message.type_ == MessageType::Error)
        {
            return Ok(InsertOutcome::QuotaExceeded);
        }
        let call = self.insert_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.armed.load(Ordering::SeqCst)
            && self
                .fail_on_call
                .is_none_or(|failed_call| call == failed_call)
        {
            if self.quota_on_failure {
                return Ok(InsertOutcome::QuotaExceeded);
            }
            return Err(PendingStorageError::Other(
                "simulated transient backend failure".into(),
            ));
        }
        self.inner.insert(row).await
    }

    async fn list(&self, recipient: &BareJid) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner.list(recipient).await
    }

    async fn claim_for_session(
        &self,
        recipient: &BareJid,
        session: &SmSessionId,
    ) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner.claim_for_session(recipient, session).await
    }

    async fn claim_batch_for_session(
        &self,
        recipient: &BareJid,
        session: &SmSessionId,
        after: Option<&PendingRowId>,
        limit: usize,
    ) -> Result<Vec<PendingRow>, PendingStorageError> {
        self.inner
            .claim_batch_for_session(recipient, session, after, limit)
            .await
    }

    async fn delete_claimed(&self, session: &SmSessionId) -> Result<u64, PendingStorageError> {
        self.inner.delete_claimed(session).await
    }

    async fn delete_row(&self, id: &PendingRowId) -> Result<u64, PendingStorageError> {
        self.inner.delete_row(id).await
    }

    async fn release_claim(&self, session: &SmSessionId) -> Result<u64, PendingStorageError> {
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
        session: &SmSessionId,
        from_exclusive: u32,
        to_inclusive: u32,
        authority: PendingAckAuthority<'_>,
    ) -> Result<u64, PendingStorageError> {
        self.inner
            .delete_acked_in_window(session, from_exclusive, to_inclusive, authority)
            .await
    }

    async fn list_orphaned_claims(
        &self,
        live_sessions: &[SmSessionId],
        claimed_before_ms: i64,
    ) -> Result<Vec<(PendingRowId, SmSessionId)>, PendingStorageError> {
        self.inner
            .list_orphaned_claims(live_sessions, claimed_before_ms)
            .await
    }

    async fn count(&self, recipient: &BareJid) -> Result<u32, PendingStorageError> {
        self.inner.count(recipient).await
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> Result<u64, PendingStorageError> {
        self.inner.delete_older_than(cutoff).await
    }

    async fn scrub_for_tombstone(
        &self,
        target: &TombstoneTarget,
    ) -> Result<u64, PendingStorageError> {
        self.inner.scrub_for_tombstone(target).await
    }
}

pub struct ReceiptCompletionFixture {
    _directory: tempfile::TempDir,
    pub source: Arc<DatabaseSmPersistence>,
    pub registry: Arc<InMemorySmSessionRegistry>,
    pub pending: Arc<DatabasePendingDeliveryStorage>,
    pub stream: SmSessionId,
}

impl ReceiptCompletionFixture {
    pub async fn new(stream: &str) -> Self {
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
        let message =
            Message::try_from(xml.parse::<Element>().expect("message XML")).expect("peer message");
        let mut session =
            detached_session_with_unacked(stream, full("alice@example.com/phone"), vec![xml]);
        session.max_resume_time = Some(0);
        session.detached_at = Instant::now() - Duration::from_secs(30);
        let received_at = session.unacked_stanzas[0].original_receipt_at;
        assert!(registry
            .store_session(session)
            .await
            .expect("store expired typed source")
            .is_empty());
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
            InsertOutcome::Inserted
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

    pub async fn assert_confirmed(&self) {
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
            message.bodies.get(&Lang::new()).map(String::as_str),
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

pub fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 1, 12, 30, 0).unwrap()
}

pub fn fixed_persistence_occupancy_session() -> OccupancySessionGeneration {
    OccupancySessionGeneration::from_uuid(
        uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").expect("uuid"),
    )
}

pub fn fixture_session(stream_id: &str) -> PersistedSession {
    PersistedSession {
        stream_id: SmSessionId::new(stream_id),
        user_id: "alice".to_string(),
        jid: full("alice@example.com/web"),
        occupancy_session: fixed_persistence_occupancy_session(),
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

pub fn fixture_unacked(stream_id: &str, sequence: u32) -> PersistedUnackedStanza {
    let mut message = Message::new(None::<Jid>);
    message.bodies.insert(Lang::new(), format!("m{sequence}"));
    PersistedUnackedStanza {
        provenance: Default::default(),
        ingress_receipts: Vec::new(),
        stream_id: SmSessionId::new(stream_id),
        sequence,
        stanza: Box::new(Stanza::Message(message)).into(),
        original_receipt_at: fixed_time(),
    }
}

pub fn append_for(session: &PersistedSession) -> PersistedIngressAppend {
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

pub async fn snapshot_db(db: &Database, stream: &SmSessionId) -> Vec<Vec<Value>> {
    let conn = db.guard().await.expect("guard");
    let mut values = Vec::new();
    for (sql, count) in [
        ("SELECT user_id, full_jid, occupancy_session, inbound_count, outbound_count, last_acked, max_resume_secs, detached_at_ms, max_resume_duration_ms, carbons_enabled, roster_interested, blocklist_interested, presence_available, presence_show, presence_status, presence_priority, replay_gap_through, presence_payloads FROM sm_sessions WHERE stream_id = ?", 18),
        ("SELECT sequence, stanza_xml, original_receipt_at_ms, ingress_receipts FROM sm_unacked WHERE stream_id = ? ORDER BY sequence", 4),
    ] {
        let mut rows = conn
            .query(sql, waddle_db::db_params![stream.to_string()])
            .await
            .expect("schema query");
        while let Some(row) = rows.next().await.expect("row fetch") {
            values.push((0..count).map(|index| row.value(index).expect("column decode")).collect());
        }
    }
    values
}
