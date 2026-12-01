//! XEP-0160 §3: lost offline storage recovers; a refused queue stays refused.
#[path = "ingress_support/extension_recovery.rs"]
mod extension_recovery_support;
#[path = "ingress_support.rs"]
pub mod ingress_support;
use ingress_support::IngressFixture;
use std::sync::Arc;
use std::time::Duration;
use waddle_server::ingress::effects::delivery::{
    ExternalDeliveryEffect, PreparedOfflineNotification,
};
use waddle_server::ingress::effects::{Effect, PlanSuppressionPolicy};
use waddle_server::ingress::{
    Deps, ExternalEffect, IngressAuthority, IngressDecisionClass, IngressSubmission, PlannedEffect,
    RecoveryEnvironment,
};
use waddle_server::pending_delivery::DatabasePendingDeliveryStorage;
use waddle_xmpp::ingress::{IngressEffectIntent, PendingDeliveryMutation};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::registry::ConnectionRegistry;
struct OfflineEnvironment {
    connections: Arc<ConnectionRegistry>,
    storage: Arc<dyn PendingDeliveryStorage>,
}
impl RecoveryEnvironment for OfflineEnvironment {
    fn recovery_deps(&self) -> Deps<'_> {
        let mut deps = Deps::new(&self.connections, "example.com");
        deps.pending_delivery_storage = Some(&self.storage);
        deps
    }
}
fn bind(authority: &IngressAuthority, environment: &Arc<OfflineEnvironment>) {
    let erased: Arc<dyn RecoveryEnvironment> = environment.clone();
    authority.bind_recovery_environment(Arc::downgrade(&erased));
}
fn offline_plan(f: &IngressFixture, origin: &str) -> (IngressSubmission, PendingRowId) {
    offline_submission(f.submission(Some(origin), "canonical offline payload"))
}
fn offline_submission(mut submission: IngressSubmission) -> (IngressSubmission, PendingRowId) {
    let row = PendingRow {
        id: PendingRowId::fresh(),
        recipient: "juliet@example.com".parse().expect("recipient"),
        original_receipt_at: chrono::Utc::now(),
        payload: PendingPayload::Transient(Box::new(submission.plan.sanitized_message.clone())),
        flushed_in_session: None,
        outbound_sequence: None,
    };
    let id = row.id.clone();
    submission
        .plan
        .intents
        .push(IngressEffectIntent::PendingDelivery {
            mutation: PendingDeliveryMutation::Transient {
                recipient: row.recipient.clone(),
                row_id: row.id.clone(),
            },
        });
    submission.plan.plan.push(
        PlannedEffect::new(Effect::External(ExternalEffect::Delivery(
            ExternalDeliveryEffect::QueueOfflineDelivery {
                row,
                prepared_notification: PreparedOfflineNotification::Suppressed,
                original_message: Box::new(submission.plan.sanitized_message.clone()),
            },
        )))
        .with_suppression(PlanSuppressionPolicy::SenderOnly),
    );
    (submission, id)
}
