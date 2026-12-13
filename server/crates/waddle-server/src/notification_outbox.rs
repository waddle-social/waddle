//! Durable user-server notification candidates and XEP-0357 outbox.
//!
//! This is scheduling/coalescing state. The canonical first-party XEP-0357
//! payload still becomes a XEP-0060 PubSub item on the Push Service boundary.

use crate::db::Rows;
use jid::{BareJid, Jid};
use minidom::Element;
use thiserror::Error;
use waddle_xmpp::inbox::storage::InboxStorage;
use waddle_xmpp::pubsub::PubSubItem;
use waddle_xmpp::push::PushSubscriptionStore;
use waddle_xmpp::xep::xep0191::{BlockingStorage, BlockingStorageError};
use waddle_xmpp::xep::{NS_DATA_FORMS, NS_PUBSUB_PUBLISH_OPTIONS};
use waddle_xmpp_core::xep0359::StanzaId;

use crate::db::{Database, DatabaseError, IntoParams, Row};
use crate::notification_activity::{
    NotificationActivity, NotificationActivityError, NotificationActivityReader,
};
mod call_outcome;
mod candidate;
mod candidate_persistence;
mod direct_envelope;
pub(crate) use direct_envelope::{direct_candidate_from_envelope, direct_message_intrinsics};
mod envelope;
pub(crate) mod groupchat_class;
pub use envelope::{candidate_from_envelope, GroupchatCandidateIdentity};
mod codec;
mod deps;
mod display_names;
mod drain;
mod enqueue;
mod gate;
mod legacy_ancestry;
mod observability;
mod payload;
mod prune;
mod publish;
mod publisher_persistence;
mod remote;
mod retraction;
pub(crate) use retraction::job_retracted_messages_in_write;
mod schema;
mod summary_body;
pub(crate) use summary_body::selected_message_body;
#[cfg(test)]
mod test_support;
mod types;
mod unanswered;
mod unanswered_sweep;

pub(crate) use call_outcome::{call_outcome_recorded, OutcomeAuthor};
pub(crate) use candidate::MISSED_CALL_WINDOW_SECONDS;
pub use candidate::{
    NotificationCall, NotificationCandidate, NotificationMessageHints,
    CALL_UNANSWERED_DEADLINE_SECONDS,
};
pub use deps::{
    active_mention_ttl_ms_from_env, DndReader, DndState, NoopDndReader, NoopRoomPolicy,
    NotificationDrainDeps, RoomPolicyStore, DEFAULT_ACTIVE_MENTION_TTL_SECONDS,
    MAX_ACTIVE_MENTION_TTL_SECONDS, MIN_ACTIVE_MENTION_TTL_SECONDS,
    WADDLE_PUSH_ACTIVE_MENTION_TTL_ENV,
};
pub use display_names::{PushDisplayNameRequest, PushDisplayNameResolver};
pub(crate) use gate::{
    evaluate_push_gate_at_dispatch, PushEvalCaches, PushEvalDeps, PushEvalStage,
    RoomPolicyCacheEntry, T1PushDispatchOutcome,
};
pub use observability::PushOutboxQueueObservation;
pub use payload::{
    build_xep0357_notification_payload, publish_options_form_type_is_xep0060,
    target_from_subscription, RichSummary, WADDLE_PUSH_CONTEXT_NS, XEP0357_SUMMARY_FORM_TYPE,
};
pub(crate) use publisher_persistence::retire_registration_outbox_in_write;
pub use remote::{RemotePushPublication, RemotePushPublishOutcome, RemotePushPublisher};
pub(crate) use types::SuppressedReason;
pub use types::{
    DrainBatch, DrainScope, NotificationCandidateInsertOutcome, NotificationClass,
    NotificationOutboxError, NotificationOutboxJob, NotificationOutboxJobId,
    NotificationOutboxPruneOutcome, NotificationOutboxPublishOutcome, NotificationOutboxStatus,
    NotificationOutboxTarget, NotificationReason, NotificationThreadId, PushServiceNodeName,
};
pub use unanswered::DueUnansweredCall;
pub(crate) use unanswered_sweep::sweep_unanswered_calls;
pub use unanswered_sweep::UnansweredCallScan;

// Internal wiring: children import shared sibling items through this facade.
use candidate::{
    require_full_sender_jid, require_full_sender_jid_set, require_sender_matches_conversation,
    require_sender_set_contains_scalar, require_sender_set_matches_conversation,
};
use codec::{decode_candidate, decode_outbox_job, decode_sender_jids, encode_sender_jids};
use gate::{xep0191_blocks_notification_candidate, xep0191_blocks_notification_job};
use payload::build_waddle_context;
use publish::policy_retry_delay_ms;
use publisher_persistence::{lock_outbox_ancestry_in_write, settle_outbox_if_unowned_in_write};
use types::{STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_PUBLISHED, STATUS_QUEUED};
use unanswered::DueCallKey;

#[derive(Clone)]
pub struct NotificationOutboxStore {
    db: Database,
    remote_publisher: remote::RemotePublisherSlot,
    push_display_names: display_names::PushDisplayNamesSlot,
}

impl NotificationOutboxStore {
    pub async fn try_new(db: Database) -> Result<Self, NotificationOutboxError> {
        let store = Self {
            db,
            remote_publisher: Default::default(),
            push_display_names: Default::default(),
        };
        store.initialize().await?;
        Ok(store)
    }

    /// Wrap a tenant database whose schema is the consolidated baseline
    /// (ADR-0022): no schema DDL or legacy adoption runs.
    pub fn from_baseline_database(db: Database) -> Result<Self, NotificationOutboxError> {
        if !db.schema_is_baseline() {
            return Err(NotificationOutboxError::Push(
                "the notification outbox needs a baseline-schema tenant database".to_string(),
            ));
        }
        let store = Self {
            db,
            remote_publisher: Default::default(),
            push_display_names: Default::default(),
        };
        store.validate_typed_schema_contract()?;
        Ok(store)
    }

    async fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, NotificationOutboxError> {
        let conn = self.db.guard().await?;
        Ok(conn.execute(sql, params).await?)
    }

    async fn query(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<Rows, NotificationOutboxError> {
        let conn = self.db.guard().await?;
        Ok(conn.query(sql, params).await?)
    }
}
