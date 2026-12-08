mod allocation;
mod decode;
pub mod executor_ops;
mod lookup;
mod query;
mod query_connection;
mod schema;
mod tenant_store;
mod tx_write;
mod write;

#[cfg(any(test, feature = "test-utils"))]
mod test_utils;

pub use allocation::{lock_archive_sequence, lock_archive_sequence_sync};
pub use query_connection::query_archive;
pub use tenant_store::TenantMamStorage;
pub use tx_write::{
    store_archived_message, store_archived_message_sync, ArchiveExpectation, MamTxStoreError,
    MamTxStoreOutcome,
};

#[cfg(test)]
mod lookup_tests;

#[cfg(test)]
mod ordinal_tests;

#[cfg(test)]
mod transaction_guard_tests;
