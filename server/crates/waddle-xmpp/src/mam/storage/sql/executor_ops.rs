//! The archive operations on any [`MamSqlExecutor`], so one implementation
//! serves the per-tenant database and the server's database facade (including
//! the per-tenant backend, ADR-0022). Transaction ownership stays with the
//! caller: writes need an executor already inside a transaction.

use jid::BareJid;
use waddle_xmpp_core::mam::{ArchivedMessage, ArchivedTombstone, MamQuery, MamResult};
use waddle_xmpp_core::xep0359::OriginId;

use super::{lookup, query_connection, write};
use crate::mam::storage::{
    MamArchiveKind, MamSqlExecutor, MamSqlSyncExecutor, MamStorageError, StoreOutcome,
    TerminalTombstoneOutcome,
};

/// Store `message` in `archive`; `conn` must be inside a write transaction.
/// A `TombstoneHit` outcome means the caller should roll back.
pub fn store_message_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive: &BareJid,
    message: &ArchivedMessage,
) -> Result<StoreOutcome, MamStorageError> {
    write::store_message_sqlite_sync(conn, archive, message)
}

pub async fn has_matching_origin_tombstone(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    message: &ArchivedMessage,
) -> Result<bool, MamStorageError> {
    Ok(write::find_origin_tombstone_sqlite(conn, archive, message)
        .await?
        .is_some())
}

pub async fn count_messages(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
) -> Result<u32, MamStorageError> {
    query_connection::count_sqlite_connection(conn, archive).await
}

pub async fn query_messages(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    archive_kind: MamArchiveKind,
    query: &MamQuery,
) -> Result<MamResult, MamStorageError> {
    query_connection::query_sqlite_connection(conn, archive, archive_kind, query).await
}

pub async fn get_message(
    conn: &mut dyn MamSqlExecutor,
    archive_id: &str,
) -> Result<Option<ArchivedMessage>, MamStorageError> {
    lookup::get_sqlite(conn, archive_id).await
}

pub async fn get_message_by_stanza_id(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    stanza_id: &str,
) -> Result<Option<ArchivedMessage>, MamStorageError> {
    lookup::get_sqlite_by_stanza_id(conn, archive, stanza_id).await
}

pub async fn get_message_by_message_id(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    message_id: &str,
) -> Result<Option<ArchivedMessage>, MamStorageError> {
    lookup::get_sqlite_by_message_id(conn, archive, message_id).await
}

pub async fn get_message_by_sender_and_origin_id(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    archive_kind: MamArchiveKind,
    sender: &jid::Jid,
    origin_id: &OriginId,
) -> Result<Option<ArchivedMessage>, MamStorageError> {
    lookup::get_sqlite_by_sender_and_origin_id(conn, archive, archive_kind, sender, origin_id).await
}

pub async fn get_message_by_archive_or_stanza_id(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    stanza_id: &str,
) -> Result<Option<ArchivedMessage>, MamStorageError> {
    lookup::sqlite(conn, archive, stanza_id).await
}

/// Tombstone `archive_id` and its corrections; `conn` must be inside a write
/// transaction so they change together.
pub fn replace_with_tombstone_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive_id: &str,
    tombstone: ArchivedTombstone,
) -> Result<bool, MamStorageError> {
    write::replace_with_tombstone_sqlite_sync(conn, archive_id, tombstone)
}

pub fn replace_with_terminal_tombstone_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive_id: &str,
    tombstone: ArchivedTombstone,
) -> Result<TerminalTombstoneOutcome, MamStorageError> {
    write::replace_with_terminal_tombstone_sqlite_sync(conn, archive_id, tombstone)
}
