use chrono::Utc;
use jid::BareJid;
use waddle_tenancy::tenant_db::TxMode;
use waddle_tenancy::TenantValue;

use super::allocation::allocate_sqlite;
use super::TenantMamStorage;
use crate::mam::storage::MamStorageError;

/// Column values of a deliberately malformed row. Every other column is NULL
/// and `to_jid` is the archive.
struct RawRow<'a> {
    from_jid: Option<&'a str>,
    thread_id: Option<&'a str>,
    parent_thread_id: Option<&'a str>,
    reply_to_id: Option<&'a str>,
    reply_to_jid: Option<&'a str>,
    message_type: &'a str,
}

impl<'a> RawRow<'a> {
    fn new() -> Self {
        Self {
            from_jid: None,
            thread_id: None,
            parent_thread_id: None,
            reply_to_id: None,
            reply_to_jid: None,
            message_type: "chat",
        }
    }
}

impl TenantMamStorage {
    async fn insert_raw_row(
        &self,
        archive_jid: &BareJid,
        archive_id: &str,
        row: RawRow<'_>,
    ) -> Result<(), MamStorageError> {
        let archive = archive_jid.to_string();
        let mut tx = self.tenant_db().begin(TxMode::Write).await?;
        let ordinal = allocate_sqlite(&mut tx, archive_jid).await?;
        let text = |value: Option<&str>| value.map_or(TenantValue::Null, TenantValue::from);
        tx.execute(
            "INSERT INTO main.mam_messages (id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq) VALUES (?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?, NULL, ?, NULL, NULL, NULL, ?, ?)",
            vec![
                TenantValue::from(archive_id),
                TenantValue::from(archive.as_str()),
                TenantValue::from(Utc::now().to_rfc3339()),
                TenantValue::from(row.from_jid.unwrap_or(archive.as_str())),
                TenantValue::from(archive.as_str()),
                text(row.thread_id),
                text(row.reply_to_id),
                text(row.reply_to_jid),
                TenantValue::from(row.message_type),
                text(row.parent_thread_id),
                TenantValue::from(ordinal.to_storage()),
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Test-only escape hatch that inserts a row directly via raw SQL,
    /// bypassing the typed encode path. Used to construct deliberately
    /// malformed rows (e.g. orphan `parent_thread_id` with NULL
    /// `thread_id`) so the decode-side hard-error contract can be
    /// tested. Gated behind `cfg(test)` for in-crate tests and the
    /// `test-utils` Cargo feature for cross-crate integration tests.
    #[doc(hidden)]
    pub async fn insert_raw_thread_columns_for_test(
        &self,
        archive_jid: &BareJid,
        archive_id: &str,
        thread_id: Option<&str>,
        parent_thread_id: Option<&str>,
    ) -> Result<(), MamStorageError> {
        self.insert_raw_row(
            archive_jid,
            archive_id,
            RawRow {
                thread_id,
                parent_thread_id,
                ..RawRow::new()
            },
        )
        .await
    }

    /// Test-only escape hatch that inserts a row with a deliberately
    /// malformed `from_jid` text column, bypassing the typed encode
    /// path. Used to construct rows that exercise the decode-side
    /// hard-error contract for `parse_archived_addressing` (a parse
    /// failure surfaces as `MamStorageError::Serialization` rather
    /// than collapsing to a sentinel JID, the data-loss bug
    /// `parse_message_jid` papered over).
    #[doc(hidden)]
    pub async fn insert_raw_from_jid_for_test(
        &self,
        archive_jid: &BareJid,
        archive_id: &str,
        raw_from: &str,
    ) -> Result<(), MamStorageError> {
        self.insert_raw_row(
            archive_jid,
            archive_id,
            RawRow {
                from_jid: Some(raw_from),
                ..RawRow::new()
            },
        )
        .await
    }

    /// Test-only escape hatch mirroring
    /// [`Self::insert_raw_thread_columns_for_test`] for the XEP-0461
    /// reply columns. Used to construct deliberately malformed rows
    /// (e.g. orphan `reply_to_jid` with NULL `reply_to_id`) so the
    /// decode-side hard-error contract for the collapsed
    /// `Option<ArchivedReply>` field can be tested.
    #[doc(hidden)]
    pub async fn insert_raw_reply_columns_for_test(
        &self,
        archive_jid: &BareJid,
        archive_id: &str,
        reply_to_id: Option<&str>,
        reply_to_jid: Option<&str>,
    ) -> Result<(), MamStorageError> {
        self.insert_raw_row(
            archive_jid,
            archive_id,
            RawRow {
                reply_to_id,
                reply_to_jid,
                ..RawRow::new()
            },
        )
        .await
    }

    /// Test-only escape hatch mirroring
    /// [`Self::insert_raw_thread_columns_for_test`] for the
    /// `message_type` column. Used to construct rows whose
    /// `message_type` SQL value is outside the closed RFC 6121
    /// §5.2.2 set (`chat`, `error`, `groupchat`, `headline`,
    /// `normal`) so the decode-side hard-error contract for the
    /// typed [`xmpp_parsers::message::MessageType`] field can be
    /// tested.
    #[doc(hidden)]
    pub async fn insert_raw_message_type_for_test(
        &self,
        archive_jid: &BareJid,
        archive_id: &str,
        raw_message_type: &str,
    ) -> Result<(), MamStorageError> {
        self.insert_raw_row(
            archive_jid,
            archive_id,
            RawRow {
                message_type: raw_message_type,
                ..RawRow::new()
            },
        )
        .await
    }
}
