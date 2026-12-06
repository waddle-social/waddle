//! [`MamStorage`] over the database facade, so XEP-0313 archives run on the
//! per-tenant backend (ADR-0022). It shares every statement with
//! `waddle_xmpp::mam::TenantMamStorage` through `waddle_xmpp::mam::executor_ops`;
//! only how a connection or transaction is obtained differs.

use async_trait::async_trait;
use jid::BareJid;
use waddle_xmpp::mam::executor_ops;
use waddle_xmpp::mam::{
    MamArchiveKind, MamStorage, MamStorageError, StoreOutcome, TerminalTombstoneOutcome,
};
use waddle_xmpp_core::mam::{ArchivedMessage, ArchivedTombstone, MamQuery, MamResult};
use waddle_xmpp_core::xep0359::OriginId;

use super::Database;

/// MAM storage on a baseline-schema tenant [`Database`].
#[derive(Clone)]
pub struct DatabaseMamStorage {
    db: Database,
}

fn storage_error(error: super::DatabaseError) -> MamStorageError {
    MamStorageError::Database(error.to_string())
}

impl DatabaseMamStorage {
    /// Wrap a tenant database whose schema is the consolidated baseline
    /// (ADR-0022); no DDL runs.
    pub fn from_baseline_database(db: Database) -> Result<Self, MamStorageError> {
        if !db.schema_is_baseline() {
            return Err(MamStorageError::Database(
                "MAM storage needs a baseline-schema tenant database".to_owned(),
            ));
        }
        Ok(Self { db })
    }

    /// Archive in `db`, whatever its backend. The `mam_messages` and
    /// `mam_archive_sequences` tables must already exist; no DDL runs.
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// The database this archive lives in.
    pub fn database(&self) -> Database {
        self.db.clone()
    }
}

#[async_trait]
impl MamStorage for DatabaseMamStorage {
    async fn store_message(
        &self,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
    ) -> Result<StoreOutcome, MamStorageError> {
        let mut tx = self.db.begin_immediate().await.map_err(storage_error)?;
        let outcome = executor_ops::store_message(&mut tx, archive_jid, message).await?;
        if matches!(outcome, StoreOutcome::TombstoneHit(_)) {
            tx.rollback().await.map_err(storage_error)?;
        } else {
            tx.commit().await.map_err(storage_error)?;
        }
        Ok(outcome)
    }

    async fn query_messages(
        &self,
        archive_jid: &BareJid,
        archive_kind: MamArchiveKind,
        query: &MamQuery,
    ) -> Result<MamResult, MamStorageError> {
        // One read snapshot, so the count and the page agree.
        let mut tx = self.db.begin_read().await.map_err(storage_error)?;
        executor_ops::query_messages(&mut tx, archive_jid, archive_kind, query).await
    }

    async fn get_message(
        &self,
        archive_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::get_message(&mut conn, archive_id).await
    }

    async fn get_message_by_stanza_id(
        &self,
        archive_jid: &BareJid,
        stanza_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::get_message_by_stanza_id(&mut conn, archive_jid, stanza_id).await
    }

    async fn get_message_by_message_id(
        &self,
        archive_jid: &BareJid,
        message_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::get_message_by_message_id(&mut conn, archive_jid, message_id).await
    }

    async fn get_message_by_sender_and_origin_id(
        &self,
        archive_jid: &BareJid,
        archive_kind: MamArchiveKind,
        sender: &jid::Jid,
        origin_id: &OriginId,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::get_message_by_sender_and_origin_id(
            &mut conn,
            archive_jid,
            archive_kind,
            sender,
            origin_id,
        )
        .await
    }

    async fn get_message_by_archive_or_stanza_id(
        &self,
        archive_jid: &BareJid,
        stanza_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::get_message_by_archive_or_stanza_id(&mut conn, archive_jid, stanza_id).await
    }

    async fn count_messages(&self, room_jid: &BareJid) -> Result<u32, MamStorageError> {
        let mut conn = self.db.guard().await.map_err(storage_error)?;
        executor_ops::count_messages(&mut conn, room_jid).await
    }

    async fn replace_with_tombstone(
        &self,
        archive_id: &str,
        tombstone: ArchivedTombstone,
    ) -> Result<bool, MamStorageError> {
        // The original and each of its XEP-0308 corrections change together.
        let mut tx = self.db.begin_immediate().await.map_err(storage_error)?;
        let replaced = executor_ops::replace_with_tombstone(&mut tx, archive_id, tombstone).await?;
        tx.commit().await.map_err(storage_error)?;
        Ok(replaced)
    }

    async fn replace_with_terminal_tombstone(
        &self,
        archive_id: &str,
        tombstone: ArchivedTombstone,
    ) -> Result<TerminalTombstoneOutcome, MamStorageError> {
        let mut tx = self.db.begin_immediate().await.map_err(storage_error)?;
        let outcome =
            executor_ops::replace_with_terminal_tombstone(&mut tx, archive_id, tombstone).await?;
        tx.commit().await.map_err(storage_error)?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
