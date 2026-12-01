//! Each actual promote -> canonical-confirm path releases portable receipts.
use super::{
    bare, detached_session_with_unacked, dm_xml, full, promote_displaced_sessions,
    run_test_shutdown_drain, test_user_registry, Arc, ConnectionRegistry, DisplacedPromotionDeps,
    Instant, PendingDeliveryStorage, QuotaPolicy,
};
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::sm_persistence::DatabaseSmPersistence;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, SmSessionId};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
use waddle_xmpp::stream_management::{InMemorySmSessionRegistry, SmSessionRegistry};

struct ReceiptCompletionFixture {
    _directory: tempfile::TempDir,
    source: Arc<DatabaseSmPersistence>,
    registry: Arc<InMemorySmSessionRegistry>,
    pending: Arc<DatabasePendingDeliveryStorage>,
    stream: SmSessionId,
}

impl ReceiptCompletionFixture {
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
