use jid::BareJid;
use sqlx::SqliteConnection;
use waddle_xmpp_core::mam::ArchiveOrdinal;

use crate::mam::storage::{MamSqlError, MamSqlExecutor};

const SQLITE_LOCK: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, 0) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq";

const SQLITE_ALLOCATE: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, 1) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq + 1 RETURNING next_seq";

fn require_transaction(in_transaction: bool) -> Result<(), MamSqlError> {
    if in_transaction {
        Ok(())
    } else {
        Err(MamSqlError::message(
            "MAM archive counter lock requires a caller-owned transaction",
        ))
    }
}

/// Lock the counter on the caller's transaction. The caller owns the
/// transaction and must hold it until the archive row is written.
pub async fn lock_archive_sequence(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
) -> Result<(), MamSqlError> {
    require_transaction(conn.in_transaction())?;
    conn.execute(SQLITE_LOCK, vec![archive.to_string().into()])
        .await?;
    Ok(())
}

/// [`lock_archive_sequence`] on an sqlx-tracked SQLite transaction.
pub async fn lock_archive_sequence_on_sqlite_connection(
    conn: &mut SqliteConnection,
    archive: &BareJid,
) -> Result<(), MamSqlError> {
    lock_archive_sequence(conn, archive).await
}

pub(super) fn decode_ordinal(value: i64) -> Result<ArchiveOrdinal, MamSqlError> {
    ArchiveOrdinal::from_storage(value).map_err(|error| MamSqlError::new(error, false))
}

pub(super) async fn allocate_sqlite(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
) -> Result<ArchiveOrdinal, MamSqlError> {
    let row = conn
        .fetch_optional(SQLITE_ALLOCATE, vec![archive.to_string().into()])
        .await?
        .ok_or_else(|| MamSqlError::message("archive sequence allocation returned no row"))?;
    decode_ordinal(row.get_i64(0)?)
}

pub(super) async fn preserve_sqlite(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
) -> Result<(), MamSqlError> {
    conn.execute("INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, ?) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)", vec![archive.to_string().into(), ordinal.to_storage().into()]).await?;
    Ok(())
}
