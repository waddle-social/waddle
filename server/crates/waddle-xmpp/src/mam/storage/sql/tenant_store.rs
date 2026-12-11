//! [`MamStorage`] on a per-tenant Turso database (ADR-0022).
//!
//! The archive tables are part of the consolidated tenant baseline schema, so
//! no DDL runs here. Every statement comes from the shared
//! [`executor_ops`](super::executor_ops) functions; only how a transaction is
//! obtained differs from the server's database facade.

use async_trait::async_trait;
use jid::BareJid;
use tracing::{instrument, Span};
use waddle_tenancy::tenant_db::{TenantTxHandle, TxMode};
use waddle_tenancy::TenantDb;
use waddle_tenancy::TenantDbError;
use waddle_xmpp_core::mam::{ArchivedMessage, ArchivedTombstone, MamQuery, MamResult};
use waddle_xmpp_core::xep0359::OriginId;

use super::executor_ops;
use crate::mam::storage::TenantTxSync;
use crate::mam::storage::{
    MamArchiveKind, MamStorage, MamStorageError, StoreOutcome, TerminalTombstoneOutcome,
};

/// How a store transaction ends when it does not commit: a rollback that still
/// hands its outcome to the caller, or a failure.
enum Unsettled {
    Rollback(StoreOutcome),
    Failed(MamStorageError),
}

impl From<TenantDbError> for Unsettled {
    fn from(error: TenantDbError) -> Self {
        Self::Failed(error.into())
    }
}

impl From<MamStorageError> for Unsettled {
    fn from(error: MamStorageError) -> Self {
        Self::Failed(error)
    }
}

/// MAM storage on a baseline-schema [`TenantDb`].
#[derive(Clone)]
pub struct TenantMamStorage {
    db: TenantDb,
    /// Keeps a temporary database directory alive for test storages.
    #[cfg(any(test, feature = "test-utils"))]
    _scratch: Option<std::sync::Arc<tempfile::TempDir>>,
}

impl TenantMamStorage {
    /// Wrap a tenant database provisioned from the baseline schema.
    pub fn from_tenant_db(db: TenantDb) -> Self {
        Self {
            db,
            #[cfg(any(test, feature = "test-utils"))]
            _scratch: None,
        }
    }

    /// The database this archive lives in.
    pub fn tenant_db(&self) -> &TenantDb {
        &self.db
    }

    async fn read_tx(&self) -> Result<TenantTxHandle, MamStorageError> {
        Ok(self.db.begin(TxMode::Read).await?)
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl TenantMamStorage {
    /// A fresh, empty archive in a temporary tenant database provisioned from
    /// the baseline schema. The database is removed when the last clone drops.
    pub async fn open_for_test() -> Result<Self, MamStorageError> {
        use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
        use waddle_tenancy::{build_template, provision_from_template, TenantDbOptions};

        let scratch = tempfile::tempdir()
            .map_err(|error| MamStorageError::Database(format!("scratch directory: {error}")))?;
        let template = scratch.path().join("template.db");
        build_template(&template, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION).await?;
        let path = scratch.path().join("tenant.db");
        provision_from_template(&template, &path).await?;
        let db = TenantDb::open(
            &path,
            TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
        )
        .await?;
        Ok(Self {
            db,
            _scratch: Some(std::sync::Arc::new(scratch)),
        })
    }
}

#[async_trait]
impl MamStorage for TenantMamStorage {
    async fn has_matching_origin_tombstone(
        &self,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
    ) -> Result<bool, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::has_matching_origin_tombstone(&mut tx, archive_jid, message).await
    }

    #[instrument(
        skip(self, message, archive_jid),
        err,
        fields(
            archive = %archive_jid,
            message_id = tracing::field::Empty,
            room = tracing::field::Empty,
        )
    )]
    async fn store_message(
        &self,
        archive_jid: &BareJid,
        message: &ArchivedMessage,
    ) -> Result<StoreOutcome, MamStorageError> {
        record_archive_span_fields(archive_jid, message);
        // The write reservation comes first: tombstone reads must not start a
        // snapshot that another writer can invalidate.
        let (archive_jid, message) = (archive_jid.clone(), message.clone());
        let settled = self
            .db
            .transaction(move |tx| {
                let outcome = executor_ops::store_message_sync(
                    &mut TenantTxSync(tx),
                    &archive_jid,
                    &message,
                )?;
                if matches!(outcome, StoreOutcome::TombstoneHit(_)) {
                    Err(Unsettled::Rollback(outcome))
                } else {
                    Ok(outcome)
                }
            })
            .await;
        match settled {
            Ok(outcome) | Err(Unsettled::Rollback(outcome)) => Ok(outcome),
            Err(Unsettled::Failed(error)) => Err(error),
        }
    }

    #[instrument(skip(self, archive_jid), fields(archive = %archive_jid))]
    async fn query_messages(
        &self,
        archive_jid: &BareJid,
        archive_kind: MamArchiveKind,
        query: &MamQuery,
    ) -> Result<MamResult, MamStorageError> {
        // One read snapshot, so the count and the page agree.
        let mut tx = self.read_tx().await?;
        executor_ops::query_messages(&mut tx, archive_jid, archive_kind, query).await
    }

    #[instrument(skip(self))]
    async fn get_message(
        &self,
        archive_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::get_message(&mut tx, archive_id).await
    }

    async fn get_message_by_stanza_id(
        &self,
        archive_jid: &BareJid,
        stanza_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::get_message_by_stanza_id(&mut tx, archive_jid, stanza_id).await
    }

    async fn get_message_by_message_id(
        &self,
        archive_jid: &BareJid,
        message_id: &str,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::get_message_by_message_id(&mut tx, archive_jid, message_id).await
    }

    async fn get_message_by_sender_and_origin_id(
        &self,
        archive_jid: &BareJid,
        archive_kind: MamArchiveKind,
        sender: &jid::Jid,
        origin_id: &OriginId,
    ) -> Result<Option<ArchivedMessage>, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::get_message_by_sender_and_origin_id(
            &mut tx,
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
        let mut tx = self.read_tx().await?;
        executor_ops::get_message_by_archive_or_stanza_id(&mut tx, archive_jid, stanza_id).await
    }

    #[instrument(skip(self, room_jid), fields(room = %room_jid))]
    async fn count_messages(&self, room_jid: &BareJid) -> Result<u32, MamStorageError> {
        let mut tx = self.read_tx().await?;
        executor_ops::count_messages(&mut tx, room_jid).await
    }

    #[instrument(skip(self, tombstone))]
    async fn replace_with_tombstone(
        &self,
        archive_id: &str,
        tombstone: ArchivedTombstone,
    ) -> Result<bool, MamStorageError> {
        // The original and each of its XEP-0308 corrections change together.
        let archive_id = archive_id.to_owned();
        self.db
            .transaction(move |tx| {
                executor_ops::replace_with_tombstone_sync(
                    &mut TenantTxSync(tx),
                    &archive_id,
                    tombstone,
                )
            })
            .await
    }

    #[instrument(skip(self, tombstone))]
    async fn replace_with_terminal_tombstone(
        &self,
        archive_id: &str,
        tombstone: ArchivedTombstone,
    ) -> Result<TerminalTombstoneOutcome, MamStorageError> {
        let archive_id = archive_id.to_owned();
        self.db
            .transaction(move |tx| {
                executor_ops::replace_with_terminal_tombstone_sync(
                    &mut TenantTxSync(tx),
                    &archive_id,
                    tombstone,
                )
            })
            .await
    }
}

/// Fill in the deferred span attributes for an archive write: the `room` label
/// only for groupchat archives, and `message_id` only when the message carries
/// a stanza id, so an id-less write leaves the field unset rather than
/// exporting `message_id=""` (#1439).
fn record_archive_span_fields(archive_jid: &BareJid, message: &ArchivedMessage) {
    if message.message_type == xmpp_parsers::message::MessageType::Groupchat {
        Span::current().record("room", tracing::field::display(archive_jid));
    }
    crate::telemetry::messages::record_span_message_id(
        message
            .stanza_id
            .as_ref()
            .map(|id| id.id.as_str())
            .unwrap_or(""),
    );
}
