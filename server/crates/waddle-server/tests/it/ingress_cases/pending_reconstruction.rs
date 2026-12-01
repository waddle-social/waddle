use super::{
    commit_submission, ArchivedMessage, CanonicalMessageRepository, Effect, IngressEffectIntent,
    IngressFixture, PlannedEffect,
};
use super::{IngressSubmission, StanzaId};
use std::sync::Arc;
use std::time::Duration;
use waddle_server::ingress::effects::delivery::{
    ExternalDeliveryEffect, PreparedOfflineNotification,
};
use waddle_server::ingress::effects::PlanSuppressionPolicy;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, ExternalEffect, ExternalOutcome, ImmediateSink, IngressDecision,
};
use waddle_server::notification_outbox::{NotificationCandidate, NotificationOutboxStore};
use waddle_server::pending_delivery::DatabasePendingDeliveryStorage;
use waddle_xmpp::ingress::{
    NotificationActivityMutation, NotificationCandidateOutcome, PendingDeliveryMutation,
};
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};
use waddle_xmpp::registry::ConnectionRegistry;

#[path = "pending_reconstruction_support.rs"]
mod support;
use support::{complete, execute, pending_plan, row};

macro_rules! dialect_tests {
    ($sqlite:ident, $test:ident $(, $argument:expr)?) => {
        #[tokio::test] async fn $sqlite() { $test(IngressFixture::sqlite().await $(, $argument)?).await; }
    };
}
dialect_tests!(pending_lost_transient_sqlite, lost_execute, false);
dialect_tests!(pending_lost_archived_sqlite, lost_execute, true);
dialect_tests!(pending_existing_row_sqlite, existing_row);
dialect_tests!(pending_policy_drift_sqlite, policy_drift, false);
dialect_tests!(pending_duplicate_candidate_sqlite, policy_drift, true);
dialect_tests!(pending_concurrent_sqlite, concurrent_replay);

dialect_tests!(pending_notification_only_sqlite, notification_only);
dialect_tests!(pending_quota_bounce_sqlite, quota_bounce);

dialect_tests!(pending_live_recipient_sqlite, live_recipient);
dialect_tests!(pending_final_quota_race_sqlite, final_quota_race);

dialect_tests!(pending_archived_kind_drift_sqlite, payload_kind_drift, true);
dialect_tests!(
    pending_transient_kind_drift_sqlite,
    payload_kind_drift,
    false
);
