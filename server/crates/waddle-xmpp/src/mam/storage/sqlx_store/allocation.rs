use jid::BareJid;
use sqlx::{Connection, SqliteConnection};
use waddle_xmpp_core::mam::ArchiveOrdinal;

const SQLITE_LOCK: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES ($1, 0) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq";

const SQLITE_ALLOCATE: &str = "INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES ($1, 1) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = next_seq + 1 RETURNING next_seq";

fn require_transaction(in_transaction: bool) -> Result<(), sqlx::Error> {
    if in_transaction {
        Ok(())
    } else {
        Err(sqlx::Error::InvalidArgument(
            "MAM archive counter lock requires an SQLx-tracked transaction".to_owned(),
        ))
    }
}

/// Lock the counter on the caller's SQLx-tracked SQLite transaction. The
/// depth-check limitation and caller duties are the same as for
/// [`lock_archive_sequence_on_connection`].
pub async fn lock_archive_sequence_on_sqlite_connection(
    conn: &mut SqliteConnection,
    archive: &BareJid,
) -> Result<(), sqlx::Error> {
    require_transaction(conn.is_in_transaction())?;
    sqlx::query(SQLITE_LOCK)
        .bind(archive.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) fn decode_ordinal(value: i64) -> Result<ArchiveOrdinal, sqlx::Error> {
    ArchiveOrdinal::from_storage(value).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

pub(super) async fn allocate_sqlite(
    conn: &mut SqliteConnection,
    archive: &BareJid,
) -> Result<ArchiveOrdinal, sqlx::Error> {
    decode_ordinal(
        sqlx::query_scalar(SQLITE_ALLOCATE)
            .bind(archive.to_string())
            .fetch_one(conn)
            .await?,
    )
}

pub(super) async fn preserve_sqlite(
    conn: &mut SqliteConnection,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO main.mam_archive_sequences (archive_jid, next_seq) VALUES ($1, $2) ON CONFLICT (archive_jid) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)")
        .bind(archive.to_string()).bind(ordinal.to_storage()).execute(conn).await?;
    Ok(())
}
