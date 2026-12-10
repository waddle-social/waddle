//! MAM storage trait and its per-tenant Turso and in-memory implementations.
//!
//! Provides persistent storage for archived messages (XEP-0313).
//! The storage layer supports:
//! - Storing messages with unique archive IDs
//! - Querying with time-based and sender filters
//! - RSM (Result Set Management) pagination

mod error;
mod executor;
mod in_memory;
mod query_semantics;
mod sql;
mod tombstone;
mod traits;

#[cfg(test)]
mod tests;

pub use error::MamStorageError;
pub use executor::{
    MamRow, MamSql, MamSqlError, MamSqlExecutor, MamSqlSyncExecutor, MamValue, TenantTxSync,
};
pub use in_memory::InMemoryMamStorage;
pub use sql::executor_ops;
pub use sql::{
    lock_archive_sequence, lock_archive_sequence_sync, query_archive, store_archived_message,
    store_archived_message_sync, ArchiveExpectation, MamTxStoreError, MamTxStoreOutcome,
    TenantMamStorage,
};
pub use traits::{MamArchiveKind, MamStorage, StoreOutcome, TerminalTombstoneOutcome};
