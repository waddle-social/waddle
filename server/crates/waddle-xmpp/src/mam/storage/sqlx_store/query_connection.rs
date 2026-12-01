//! MAM pagination on caller-owned database connections.

use std::collections::HashSet;

use jid::BareJid;
use sqlx::SqliteConnection;
use waddle_xmpp_core::mam::{ArchiveOrdinal, MamQuery, MamResult};

use super::decode::decode_message_row;
use super::query::{push_sqlite_mam_filters, WithFilter};
use super::schema::SELECT_COLUMNS;
use super::SqlxMamStorage;
use crate::mam::storage::query_semantics::{
    finalize_result, missing_requested_id_in_set, uses_backward_pagination,
};
use crate::mam::storage::{MamArchiveKind, MamSql, MamSqlExecutor, MamStorageError};

impl SqlxMamStorage {
    pub async fn count_messages_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive: &BareJid,
    ) -> Result<u32, MamStorageError> {
        count_sqlite_connection(conn, archive).await
    }

    /// Query a MAM archive using one caller-owned SQLite connection.
    ///
    /// No pool is opened, and transaction ownership remains with the caller.
    pub async fn query_on_sqlite_connection(
        conn: &mut SqliteConnection,
        archive: &BareJid,
        archive_kind: MamArchiveKind,
        query: &MamQuery,
    ) -> Result<MamResult, MamStorageError> {
        require_transaction(MamSqlExecutor::in_transaction(&*conn))?;
        query_sqlite_connection(conn, archive, archive_kind, query).await
    }
}

pub(super) async fn count_sqlite_connection(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
) -> Result<u32, MamStorageError> {
    let mut query = MamSql::new("SELECT COUNT(*) FROM main.mam_messages WHERE room_jid = ");
    query.push_bind(archive.to_string());
    let count = scalar_i64(query, conn).await?;
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

fn require_transaction(in_transaction: bool) -> Result<(), MamStorageError> {
    if in_transaction {
        Ok(())
    } else {
        Err(MamStorageError::Database(
            "MAM query requires a caller-owned transaction".to_owned(),
        ))
    }
}

/// Query a MAM archive on any [`MamSqlExecutor`]; transaction ownership
/// remains with the caller.
pub async fn query_archive(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    archive_kind: MamArchiveKind,
    query: &MamQuery,
) -> Result<MamResult, MamStorageError> {
    query_sqlite_connection(conn, archive, archive_kind, query).await
}

pub(super) async fn query_sqlite_connection(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    archive_kind: MamArchiveKind,
    query: &MamQuery,
) -> Result<MamResult, MamStorageError> {
    let relation = "main.mam_messages";
    let filter_before = match query.filter_before_id.as_deref() {
        Some(id) => Some(cursor_sqlite(conn, relation, archive, id).await?),
        None => None,
    };
    let filter_after = match query.filter_after_id.as_deref() {
        Some(id) => Some(cursor_sqlite(conn, relation, archive, id).await?),
        None => None,
    };
    ensure_requested_ids_exist_sqlite(conn, relation, archive, &query.ids).await?;

    let with_filter = query
        .with
        .as_ref()
        .map(|with| WithFilter::new(archive, archive_kind, with));
    let archive_jid = archive.to_string();
    let mut count = MamSql::new(format!("SELECT COUNT(*) FROM {relation} WHERE room_jid = "));
    push_sqlite_mam_filters(
        &mut count,
        &archive_jid,
        query,
        with_filter.as_ref(),
        filter_before,
        filter_after,
    );
    let count = scalar_i64(count, &mut *conn).await?;

    let mut page = MamSql::new(format!(
        "SELECT {SELECT_COLUMNS} FROM {relation} WHERE room_jid = "
    ));
    push_sqlite_mam_filters(
        &mut page,
        &archive_jid,
        query,
        with_filter.as_ref(),
        filter_before,
        filter_after,
    );
    if let Some(id) = query.before_id.as_deref().filter(|id| !id.is_empty()) {
        let position = cursor_sqlite(conn, relation, archive, id).await?;
        page.push(" AND archive_seq < ")
            .push_bind(position.to_storage());
    }
    if let Some(id) = query.after_id.as_deref() {
        let position = cursor_sqlite(conn, relation, archive, id).await?;
        page.push(" AND archive_seq > ")
            .push_bind(position.to_storage());
    }
    page.push(if uses_backward_pagination(query) {
        " ORDER BY archive_seq DESC"
    } else {
        " ORDER BY archive_seq ASC"
    });
    page.push(" LIMIT ")
        .push_bind(i64::from(query.max.unwrap_or(100).min(500)) + 1);
    // XEP-0059 §2.6: start the page at an index of the filtered set.
    if let Some(index) = query.index {
        page.push(" OFFSET ").push_bind(i64::from(index));
    }
    let rows = page.fetch_all(&mut *conn).await?;
    let messages = rows
        .iter()
        .map(decode_message_row)
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = finalize_result(
        messages,
        query,
        Some(u32::try_from(count).unwrap_or(u32::MAX)),
    );
    if let Some(first) = result.messages.first() {
        // XEP-0059 §2.1: `first index` is the page's position in the
        // filtered set, which a requested index fixes by definition.
        result.first_index = match query.index {
            Some(index) => Some(index),
            None => {
                let ordinal = first
                    .ordinal
                    .ok_or_else(|| MamStorageError::MissingOrdinal(first.id.clone()))?;
                let mut before =
                    MamSql::new(format!("SELECT COUNT(*) FROM {relation} WHERE room_jid = "));
                push_sqlite_mam_filters(
                    &mut before,
                    &archive_jid,
                    query,
                    with_filter.as_ref(),
                    filter_before,
                    filter_after,
                );
                before
                    .push(" AND archive_seq < ")
                    .push_bind(ordinal.to_storage());
                let before = scalar_i64(before, &mut *conn).await?;
                Some(u32::try_from(before).unwrap_or(u32::MAX))
            }
        };
    }
    Ok(result)
}

async fn cursor_sqlite(
    conn: &mut dyn MamSqlExecutor,
    relation: &str,
    archive: &BareJid,
    id: &str,
) -> Result<ArchiveOrdinal, MamStorageError> {
    let mut query = MamSql::new(format!(
        "SELECT {SELECT_COLUMNS} FROM {relation} WHERE room_jid = "
    ));
    query.push_bind(archive.to_string());
    query.push(" AND id = ").push_bind(id);
    let row = query.fetch_optional(conn).await?;
    let message = row
        .as_ref()
        .map(decode_message_row)
        .transpose()?
        .ok_or_else(|| MamStorageError::NotFound(id.to_owned()))?;
    message
        .ordinal
        .ok_or(MamStorageError::MissingOrdinal(message.id))
}

async fn ensure_requested_ids_exist_sqlite(
    conn: &mut dyn MamSqlExecutor,
    relation: &str,
    archive: &BareJid,
    requested: &[String],
) -> Result<(), MamStorageError> {
    if requested.is_empty() {
        return Ok(());
    }
    let mut query = MamSql::new(format!("SELECT id FROM {relation} WHERE room_jid = "));
    query.push_bind(archive.to_string());
    query.push(" AND id IN (");
    query.push_bind_list(requested.iter().map(String::as_str));
    query.push(")");
    let available = query
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| row.get_text(0))
        .collect::<Result<Vec<_>, _>>()?;
    let available = available.iter().map(String::as_str).collect::<HashSet<_>>();
    if let Some(missing) = missing_requested_id_in_set(&available, requested) {
        return Err(MamStorageError::NotFound(missing));
    }
    Ok(())
}

async fn scalar_i64(query: MamSql, conn: &mut dyn MamSqlExecutor) -> Result<i64, MamStorageError> {
    let row = query
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| MamStorageError::Database("scalar query returned no row".to_owned()))?;
    Ok(row.get_i64(0)?)
}
