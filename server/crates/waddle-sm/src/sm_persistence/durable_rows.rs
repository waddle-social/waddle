//! Transaction-scoped access to `sm_sessions` and `sm_unacked` rows.
//!
//! The durable session authority stores a detached session's resource
//! snapshot and its retained frames in these relations, inside the
//! transaction that holds its session row lock. Every function here runs on
//! the caller's transaction and uses the portable store's row encoding, so a
//! row written by either writer decodes the same way.

use waddle_xmpp::auth::AuthenticatedPrincipalRef;
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    PersistedSession, PersistedUnackedStanza, SmPersistenceError,
};

use super::atomic_store::{upsert_session_in_write, PreparedSnapshot};
use super::codec::{bounded_provenance_projection, decode_session, decode_unacked};
use super::implementation::insert_unacked_in_write;
use waddle_db::{Database, Rows, Transaction, WriteTransaction};

fn storage(error: waddle_db::DatabaseError) -> SmPersistenceError {
    SmPersistenceError::Other(error.to_string())
}

/// Write the session row for `session` with its principal reference.
pub(crate) fn store_resource_snapshot_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    principal: &AuthenticatedPrincipalRef,
    session: &PersistedSession,
) -> Result<(), SmPersistenceError> {
    let prepared = PreparedSnapshot::new(Some(principal), session.clone(), Vec::new())?;
    upsert_session_in_write(tx, &prepared)
}

const RESOURCE_SQL: &str =
    "SELECT stream_id, user_id, full_jid, occupancy_session, inbound_count, \
                    outbound_count, last_acked, max_resume_secs, detached_at_ms, \
                    max_resume_duration_ms, carbons_enabled, roster_interested, \
                    blocklist_interested, presence_available, presence_show, \
                    presence_status, presence_priority, replay_gap_through, \
                    presence_payloads \
             FROM sm_sessions WHERE stream_id = ?";

fn first_session(mut rows: Rows) -> Result<Option<PersistedSession>, SmPersistenceError> {
    match rows.next_row() {
        Some(row) => decode_session(&row).map(Some),
        None => Ok(None),
    }
}

/// The stored resource snapshot: one autocommit read.
pub(crate) async fn load_resource_snapshot(
    db: &Database,
    stream_id: &SmSessionId,
) -> Result<Option<PersistedSession>, SmPersistenceError> {
    let rows = db
        .guard()
        .await
        .map_err(storage)?
        .query(
            RESOURCE_SQL,
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .await
        .map_err(storage)?;
    first_session(rows)
}

pub(crate) fn load_resource_snapshot_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<Option<PersistedSession>, SmPersistenceError> {
    let rows = tx
        .query(
            RESOURCE_SQL,
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .map_err(storage)?;
    first_session(rows)
}

pub(crate) fn delete_resource_snapshot_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<(), SmPersistenceError> {
    tx.execute(
        "DELETE FROM sm_sessions WHERE stream_id = ?",
        waddle_db::db_params![stream_id.as_str().to_string()],
    )
    .map_err(storage)?;
    Ok(())
}

/// Insert one retained frame under its stored sequence.
pub(crate) fn append_unacked_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    frame: &PersistedUnackedStanza,
) -> Result<(), SmPersistenceError> {
    insert_unacked_in_write(tx, frame)
}

fn unacked_sql() -> String {
    let provenance = bounded_provenance_projection("provenance");
    format!(
        "SELECT stream_id, sequence, stanza_xml, original_receipt_at_ms, \
                ingress_receipts, {provenance} \
         FROM sm_unacked WHERE stream_id = ? ORDER BY sequence ASC"
    )
}

fn frames_of(mut rows: Rows) -> Result<Vec<PersistedUnackedStanza>, SmPersistenceError> {
    let mut frames = Vec::new();
    while let Some(row) = rows.next_row() {
        frames.push(decode_unacked(&row)?);
    }
    Ok(frames)
}

/// Every retained frame of the stream, in stored sequence order: one
/// autocommit read. The caller orders them by ordinal, since stored
/// sequences wrap.
pub(crate) async fn load_unacked(
    db: &Database,
    stream_id: &SmSessionId,
) -> Result<Vec<PersistedUnackedStanza>, SmPersistenceError> {
    let rows = db
        .guard()
        .await
        .map_err(storage)?
        .query(
            &unacked_sql(),
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .await
        .map_err(storage)?;
    frames_of(rows)
}

/// [`load_unacked`] inside a read snapshot that a caller holds for several reads.
pub(crate) async fn load_unacked_in_read(
    tx: &mut Transaction<'_>,
    stream_id: &SmSessionId,
) -> Result<Vec<PersistedUnackedStanza>, SmPersistenceError> {
    let rows = tx
        .query(
            &unacked_sql(),
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .await
        .map_err(storage)?;
    frames_of(rows)
}

pub(crate) fn load_unacked_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<Vec<PersistedUnackedStanza>, SmPersistenceError> {
    let rows = tx
        .query(
            &unacked_sql(),
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .map_err(storage)?;
    frames_of(rows)
}

/// Delete the frames whose stored sequence lies in the wrapping interval
/// `(after, through]`.
pub(crate) fn delete_unacked_through_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
    after: u32,
    through: u32,
) -> Result<(), SmPersistenceError> {
    let stream = stream_id.as_str().to_string();
    let (sql, params) = if after <= through {
        (
            "DELETE FROM sm_unacked WHERE stream_id = ? AND sequence > ? AND sequence <= ?",
            waddle_db::db_params![stream, i64::from(after), i64::from(through)],
        )
    } else {
        // The interval crosses the counter wrap.
        (
            "DELETE FROM sm_unacked WHERE stream_id = ? AND (sequence > ? OR sequence <= ?)",
            waddle_db::db_params![stream, i64::from(after), i64::from(through)],
        )
    };
    tx.execute(sql, params).map_err(storage)?;
    Ok(())
}

pub(crate) fn delete_all_unacked_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<(), SmPersistenceError> {
    tx.execute(
        "DELETE FROM sm_unacked WHERE stream_id = ?",
        waddle_db::db_params![stream_id.as_str().to_string()],
    )
    .map_err(storage)?;
    Ok(())
}

/// Payload bytes of the stream's retained frames.
pub(crate) fn retained_payload_bytes_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
) -> Result<u64, SmPersistenceError> {
    let length = "length(CAST(stanza_xml AS BLOB))";
    let bigint = waddle_db::i64_sql_type();
    let mut rows = tx
        .query(
            &format!(
                "SELECT CAST(COALESCE(SUM({length}), 0) AS {bigint}) \
                 FROM sm_unacked WHERE stream_id = ?"
            ),
            waddle_db::db_params![stream_id.as_str().to_string()],
        )
        .map_err(storage)?;
    let row = rows
        .next_row()
        .ok_or_else(|| SmPersistenceError::Other("retained byte sum returned no row".into()))?;
    let bytes: i64 = row.get(0).map_err(storage)?;
    u64::try_from(bytes)
        .map_err(|_| SmPersistenceError::Other("retained byte sum is negative".into()))
}
