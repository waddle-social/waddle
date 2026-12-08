use super::{
    async_trait, debug, info, instrument, BareJid, Database, InsertOutcome, IntoParams,
    PendingDeliveryStorage, PendingPayload, PendingRow, PendingRowId, PendingStorageError,
    QuotaPolicy, SmSessionId,
};
use std::collections::HashSet;
use waddle_db::Rows;
use waddle_db::Transaction;
use waddle_db::Value;
use waddle_db::WriteTransaction;
use waddle_xmpp::pending_delivery::storage::{PendingClaim, PendingClaimPhase, PendingClaimToken};

mod ack_windows;
mod custody;
mod recovery_order;
mod retired;
mod schema;

use super::codec::{decode_row, serialize_message, PAYLOAD_KIND_ARCHIVED, PAYLOAD_KIND_TRANSIENT};

use waddle_xmpp::ownership::{
    ClaimError, ClaimStore, CurrentNodeIdentityGuard, Entity, EntityType, SharedNodeIdentity,
};
use waddle_xmpp::stream_management::persistence::SmClaimFence;

mod implementation;
use implementation::assert_insert_fence;
use implementation::claim_error_to_pending_storage_error;
pub use implementation::contains_in_transaction;
pub use implementation::contains_in_write;
pub use implementation::insert_in_transaction;
pub use implementation::insert_in_write;
pub use implementation::mark_notification_outboxed_in_write;
pub use implementation::DatabasePendingDeliveryStorage;
pub use implementation::PendingInsertFence;
pub use schema::bootstrap_schema_owner as bootstrap_pending_delivery_owner_schema;
