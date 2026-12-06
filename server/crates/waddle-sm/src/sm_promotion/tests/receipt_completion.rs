//! Each actual promote -> canonical-confirm path releases portable receipts.
use super::{
    detached_session_with_unacked, full, promote_displaced_sessions, test_user_registry, Arc,
    ConnectionRegistry, DisplacedPromotionDeps, PendingDeliveryStorage,
};
use crate::test_support::ReceiptCompletionFixture;
use waddle_xmpp::stream_management::SmSessionRegistry;

#[tokio::test]
async fn displaced_completion_deletes_portable_receipts() {
    let fixture = ReceiptCompletionFixture::new("receipt-displaced").await;
    let displaced = fixture
        .registry
        .store_session(detached_session_with_unacked(
            "receipt-surviving-stream",
            full("carol@example.com/web"),
            Vec::new(),
        ))
        .await
        .expect("displace source");
    assert_eq!(displaced.len(), 1);
    let pending: Arc<dyn PendingDeliveryStorage> = fixture.pending.clone();
    let connections = ConnectionRegistry::new();
    let users = test_user_registry();
    let blocking = waddle_xmpp::xep::xep0191::InMemoryBlockingStorage::new();
    let outcome = promote_displaced_sessions(
        displaced,
        DisplacedPromotionDeps {
            sm_registry: fixture.registry.as_ref(),
            connection_registry: &connections,
            user_registry: &users,
            pending_storage: &pending,
            blocking_storage: &blocking,
            server_domain: "example.com",
        },
    )
    .await;
    assert_eq!(
        outcome.completed_stream_ids().collect::<Vec<_>>(),
        vec![fixture.stream.as_str()]
    );
    fixture.assert_confirmed().await;
}
