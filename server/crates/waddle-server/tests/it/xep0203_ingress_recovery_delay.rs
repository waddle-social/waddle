//! XEP-0203: recovery keeps the original offline delivery timestamp.
#[path = "ingress_support.rs"]
pub mod ingress_support;

use ingress_support::IngressFixture;
use std::sync::Arc;
use std::time::Duration;
use waddle_server::ingress::effects::delivery::{
    ExternalDeliveryEffect, PreparedOfflineNotification,
};
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::{
    Deps, ExternalEffect, IngressDecisionClass, IngressSubmission, PlannedEffect,
    RecoveryEnvironment,
};
use waddle_server::ingress_uow::CanonicalMessageRepository;
use waddle_server::pending_delivery::DatabasePendingDeliveryStorage;
use waddle_xmpp::ingress::{IngressEffectIntent, PendingDeliveryMutation};
use waddle_xmpp::pending_delivery::flush::{
    build_replay_stanza, MaterializedPayload, ReplayReason,
};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::xep::NS_DELAY;

struct OfflineRecoveryEnvironment {
    connections: ConnectionRegistry,
    pending: Arc<dyn PendingDeliveryStorage>,
}
impl RecoveryEnvironment for OfflineRecoveryEnvironment {
    fn recovery_deps(&self) -> Deps<'_> {
        let mut deps = Deps::new(&self.connections, "example.com");
        deps.pending_delivery_storage = Some(&self.pending);
        deps
    }
}
fn offline_submission(fixture: &IngressFixture, origin: &str) -> IngressSubmission {
    let mut submission = fixture.submission(Some(origin), "original delayed body");
    let row = PendingRow {
        id: PendingRowId::fresh(),
        recipient: "juliet@example.com".parse().expect("recipient"),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Transient(Box::new(submission.plan.sanitized_message.clone())),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    submission
        .plan
        .intents
        .push(IngressEffectIntent::PendingDelivery {
            mutation: PendingDeliveryMutation::Transient {
                recipient: row.recipient.clone(),
                row_id: row.id.clone(),
            },
        });
    submission
        .plan
        .plan
        .push(PlannedEffect::new(Effect::External(
            ExternalEffect::Delivery(ExternalDeliveryEffect::QueueOfflineDelivery {
                row,
                prepared_notification: PreparedOfflineNotification::Suppressed,
                original_message: Box::new(submission.plan.sanitized_message.clone()),
            }),
        )));
    submission
}
async fn wait_for_terminal_count(fixture: &IngressFixture, expected: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if fixture
                .count("ingress_messages WHERE terminal_at IS NOT NULL")
                .await
                == expected
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("maintenance completes pending delivery");
}
