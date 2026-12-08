//! Database-backed storage for Waddle inbox projections.

use crate::db::DatabaseError;
use crate::db::Row;
use crate::db::Rows;
use crate::db::Transaction;
use crate::db::Value;
use std::path::Path;
use std::sync::Arc;

use crate::db::{DatabaseConfig, IntoParams};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jid::BareJid;
use tracing::{info, instrument};
use waddle_xmpp::inbox::storage::{
    GroupchatNotificationRecovery, GroupchatNotificationRecoveryKey, InboxCounts, InboxStorage,
    InboxStorageError,
};
use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::xep::CallThreadDuration;
use waddle_xmpp_core::xep0359::StanzaId;

use crate::db::Database;

mod codec;
mod open;
mod schema;

use codec::{decode_row, encode_call_thread_columns, encode_kind, SELECT_COLS};
pub use open::build_inbox_storage;

#[cfg(test)]
mod tests;

mod implementation;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use implementation::find_in_transaction;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use implementation::get_in_prepared_transaction;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use implementation::insert_groupchat_notification_recovery_in_transaction;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use implementation::mark_read_through_in_transaction;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use implementation::upsert_in_prepared_transaction;
#[cfg(test)]
pub(crate) use implementation::upsert_in_transaction;
pub use implementation::DatabaseInboxStorage;
pub use implementation::InboxDecodeError;
pub use implementation::InboxTxError;
pub(crate) use implementation::{
    find_in_write, get_in_write, insert_groupchat_notification_recovery_in_write,
    mark_read_through_in_write, upsert_in_write,
};
pub use schema::bootstrap_schema_owner as bootstrap_inbox_owner_schema;
