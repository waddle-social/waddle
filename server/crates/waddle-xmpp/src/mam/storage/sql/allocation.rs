use jid::BareJid;
use waddle_xmpp_core::mam::ArchiveOrdinal;

use crate::mam::storage::{MamRow, MamSql, MamSqlError, MamSqlExecutor, MamSqlSyncExecutor};

const SQLITE_LOCK: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (?, 0) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq";

const SQLITE_ALLOCATE_HEAD: &str =
    "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (";
const SQLITE_ALLOCATE_TAIL: &str =
    ", 1) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq + 1 RETURNING next_seq";
const SQLITE_PRESERVE_HEAD: &str =
    "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES (";
const SQLITE_PRESERVE_TAIL: &str =
    ") ON CONFLICT (archive_jid) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)";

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

/// [`lock_archive_sequence`] for code that already runs on the writer thread.
pub fn lock_archive_sequence_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive: &BareJid,
) -> Result<(), MamSqlError> {
    require_transaction(conn.in_transaction())?;
    conn.execute(SQLITE_LOCK, vec![archive.to_string().into()])?;
    Ok(())
}

pub(super) fn decode_ordinal(value: i64) -> Result<ArchiveOrdinal, MamSqlError> {
    ArchiveOrdinal::from_storage(value).map_err(|error| MamSqlError::new(error, false))
}

/// The allocation statement: bumps the archive's counter and returns it.
fn allocate_statement(archive: &BareJid) -> MamSql {
    let mut statement = MamSql::new(SQLITE_ALLOCATE_HEAD);
    statement
        .push_bind(archive.to_string())
        .push(SQLITE_ALLOCATE_TAIL);
    statement
}

fn allocated_ordinal(row: Option<MamRow>) -> Result<ArchiveOrdinal, MamSqlError> {
    let row =
        row.ok_or_else(|| MamSqlError::message("archive sequence allocation returned no row"))?;
    decode_ordinal(row.get_i64(0)?)
}

/// The statement that keeps the counter at or above a recorded ordinal.
fn preserve_statement(archive: &BareJid, ordinal: ArchiveOrdinal) -> MamSql {
    let mut statement = MamSql::new(SQLITE_PRESERVE_HEAD);
    statement
        .push_bind(archive.to_string())
        .push(", ")
        .push_bind(ordinal.to_storage())
        .push(SQLITE_PRESERVE_TAIL);
    statement
}

pub(super) async fn allocate_sqlite(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
) -> Result<ArchiveOrdinal, MamSqlError> {
    allocated_ordinal(allocate_statement(archive).fetch_optional(conn).await?)
}

pub(super) fn allocate_sqlite_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive: &BareJid,
) -> Result<ArchiveOrdinal, MamSqlError> {
    allocated_ordinal(allocate_statement(archive).fetch_optional_sync(conn)?)
}

pub(super) async fn preserve_sqlite(
    conn: &mut dyn MamSqlExecutor,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
) -> Result<(), MamSqlError> {
    preserve_statement(archive, ordinal).execute(conn).await?;
    Ok(())
}

pub(super) fn preserve_sqlite_sync(
    conn: &mut dyn MamSqlSyncExecutor,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
) -> Result<(), MamSqlError> {
    preserve_statement(archive, ordinal).execute_sync(conn)?;
    Ok(())
}
