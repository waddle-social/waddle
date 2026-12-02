mod allocation;
mod decode;
pub mod executor_ops;
mod impls;
mod lookup;
mod query;
mod query_connection;
mod schema;
mod tx_write;
mod write;

#[cfg(any(test, feature = "test-utils"))]
mod test_utils;

use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use tracing::info;

pub use allocation::{lock_archive_sequence, lock_archive_sequence_on_sqlite_connection};
pub use query_connection::query_archive;
use schema::{ensure_sqlite_parent_dir, is_in_memory_sqlite};
pub use tx_write::{
    store_archived_message, store_archived_message_on_sqlite_connection, ArchiveExpectation,
    MamTxStoreError, MamTxStoreOutcome,
};

use super::MamStorageError;

/// sqlx-backed MAM storage implementation.
#[derive(Clone)]
pub struct SqlxMamStorage {
    pub(super) pool: SqlitePool,
}

impl SqlxMamStorage {
    /// Initialize MAM on an existing SQLite pool so ingress transactions and
    /// archive reads share the same physical database, including private tests.
    pub async fn from_sqlite_pool(pool: SqlitePool) -> Result<Self, MamStorageError> {
        let storage = Self { pool };
        storage.initialize().await?;
        Ok(storage)
    }

    pub async fn open(database_url: &str) -> Result<Self, MamStorageError> {
        ensure_sqlite_parent_dir(database_url)?;
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(|error| MamStorageError::Database(error.to_string()))?
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal);
        let max_connections = if is_in_memory_sqlite(database_url) {
            1
        } else {
            10
        };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await?;

        let storage = Self { pool };
        storage.initialize().await?;
        info!("MAM storage initialized");
        Ok(storage)
    }

    pub async fn open_in_memory() -> Result<Self, MamStorageError> {
        Self::open("sqlite::memory:").await
    }

    /// Expose the underlying SQLite pool.
    pub fn sqlite_pool(&self) -> Option<&SqlitePool> {
        Some(&self.pool)
    }

    async fn initialize(&self) -> Result<(), MamStorageError> {
        schema::ensure_sqlite_schema(&self.pool).await
    }
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::SqlxMamStorage;

    #[tokio::test]
    async fn storage_exposes_its_sqlite_pool() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("sqlite pool");
        let storage = SqlxMamStorage { pool: pool.clone() };

        assert!(!storage.sqlite_pool().expect("sqlite pool").is_closed());
    }
}

#[cfg(test)]
mod lookup_tests;

#[cfg(test)]
mod ordinal_tests;

#[cfg(test)]
mod transaction_guard_tests;
