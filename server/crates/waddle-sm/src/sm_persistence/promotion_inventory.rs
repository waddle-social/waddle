//! Atomic suffix allocation for non-resumable promotion custody.
use waddle_db::{Database, Rows, Transaction, WriteTransaction};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    PersistedUnackedStanza, PromotionAppendOutcome, SmAckWindow, SmAcknowledgementMode,
    SmPersistenceError,
};

fn storage_error(error: impl std::fmt::Display) -> SmPersistenceError {
    SmPersistenceError::Other(error.to_string())
}

/// Retire only an existing canonical source, preserving its unacknowledged
/// suffix. The caller owns the transaction and any required ownership fence.
pub(crate) async fn acknowledge(
    tx: &mut Transaction<'_>,
    stream_id: &SmSessionId,
    acknowledged_h: u32,
    mode: SmAcknowledgementMode,
) -> Result<(), SmPersistenceError> {
    let sql = "SELECT outbound_count, last_acked FROM sm_sessions WHERE stream_id = ?";
    let mut rows = tx
        .query(sql, waddle_db::db_params![stream_id.as_str()])
        .await
        .map_err(storage_error)?;
    let row = rows
        .next()
        .await
        .map_err(storage_error)?
        .ok_or_else(|| storage_error("Expired SM promotion source is missing"))?;
    let outbound =
        u32::try_from(row.get::<i64>(0).map_err(storage_error)?).map_err(storage_error)?;
    let last_acked =
        u32::try_from(row.get::<i64>(1).map_err(storage_error)?).map_err(storage_error)?;
    let acknowledged = acknowledged_h.wrapping_sub(last_acked);
    if acknowledged >= 0x8000_0000 || acknowledged > outbound.wrapping_sub(last_acked) {
        return Err(storage_error(
            "Expired SM acknowledgement exceeds canonical outbound count",
        ));
    }
    drop(rows);
    super::ingress_append::complete_through(tx, stream_id, last_acked, acknowledged_h).await?;
    tx.execute(
        "DELETE FROM sm_unacked WHERE stream_id = ? \
         AND ((sequence - ? + 4294967296) % 4294967296) > 0 \
         AND ((sequence - ? + 4294967296) % 4294967296) <= ?",
        waddle_db::db_params![
            stream_id.as_str(),
            i64::from(last_acked),
            i64::from(last_acked),
            i64::from(acknowledged),
        ],
    )
    .await
    .map_err(storage_error)?;
    if acknowledged > 0 {
        tx.execute(
            "INSERT INTO sm_acknowledged_windows (stream_id, from_exclusive, to_inclusive) \
             VALUES (?, ?, ?) ON CONFLICT (stream_id, from_exclusive, to_inclusive) DO NOTHING",
            waddle_db::db_params![
                stream_id.as_str(),
                i64::from(last_acked),
                i64::from(acknowledged_h)
            ],
        )
        .await
        .map_err(storage_error)?;
    }
    let sql = if mode == SmAcknowledgementMode::RetireForPromotion {
        "UPDATE sm_sessions SET last_acked = ?, max_resume_secs = 0, max_resume_duration_ms = 0 WHERE stream_id = ?"
    } else {
        "UPDATE sm_sessions SET last_acked = ? WHERE stream_id = ?"
    };
    tx.execute(
        sql,
        waddle_db::db_params![i64::from(acknowledged_h), stream_id.as_str()],
    )
    .await
    .map_err(storage_error)?;
    Ok(())
}

/// Serialize deletion with ACK publication, then fail closed while settlement remains.
pub(crate) async fn require_settled(
    tx: &mut Transaction<'_>,
    stream_id: &SmSessionId,
) -> Result<(), SmPersistenceError> {
    let sql = "SELECT stream_id FROM sm_sessions WHERE stream_id = ?";
    let mut source = tx
        .query(sql, waddle_db::db_params![stream_id.as_str()])
        .await
        .map_err(storage_error)?;
    let _ = source.next().await.map_err(storage_error)?;
    drop(source);
    if !pending(tx, stream_id).await?.is_empty() {
        return Err(storage_error("SM acknowledgement settlement is pending"));
    }
    Ok(())
}

const PENDING_SQL: &str = "SELECT from_exclusive, to_inclusive FROM sm_acknowledged_windows WHERE stream_id = ? ORDER BY from_exclusive, to_inclusive";

fn windows_of(mut rows: Rows) -> Result<Vec<SmAckWindow>, SmPersistenceError> {
    let mut windows = Vec::new();
    while let Some(row) = rows.next_row() {
        windows.push(SmAckWindow {
            from_exclusive: u32::try_from(row.get::<i64>(0).map_err(storage_error)?)
                .map_err(storage_error)?,
            to_inclusive: u32::try_from(row.get::<i64>(1).map_err(storage_error)?)
                .map_err(storage_error)?,
        });
    }
    Ok(windows)
}

pub(crate) async fn pending(
    tx: &mut Transaction<'_>,
    stream_id: &SmSessionId,
) -> Result<Vec<SmAckWindow>, SmPersistenceError> {
    let rows = tx
        .query(PENDING_SQL, waddle_db::db_params![stream_id.as_str()])
        .await
        .map_err(storage_error)?;
    windows_of(rows)
}

/// The acknowledgement windows awaiting settlement: one read, no transaction.
pub(crate) async fn pending_in(
    db: &Database,
    stream_id: &SmSessionId,
) -> Result<Vec<SmAckWindow>, SmPersistenceError> {
    let conn = db.guard().await.map_err(storage_error)?;
    let rows = conn
        .query(PENDING_SQL, waddle_db::db_params![stream_id.as_str()])
        .await
        .map_err(storage_error)?;
    windows_of(rows)
}

pub(crate) async fn claim_protected_streams(
    db: &Database,
) -> Result<Vec<SmSessionId>, SmPersistenceError> {
    let conn = db.guard().await.map_err(storage_error)?;
    let mut rows = conn
        .query(
            "SELECT stream_id FROM sm_sessions UNION SELECT stream_id FROM sm_acknowledged_windows ORDER BY stream_id",
            (),
        )
        .await
        .map_err(storage_error)?;
    let mut streams = Vec::new();
    while let Some(row) = rows.next_row() {
        streams.push(SmSessionId::new(
            row.get::<String>(0).map_err(storage_error)?,
        ));
    }
    Ok(streams)
}

pub(crate) fn confirm_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stream_id: &SmSessionId,
    window: SmAckWindow,
) -> Result<(), SmPersistenceError> {
    tx.execute(
        "DELETE FROM sm_acknowledged_windows WHERE stream_id = ? AND from_exclusive = ? AND to_inclusive = ?",
        waddle_db::db_params![stream_id.as_str(), i64::from(window.from_exclusive), i64::from(window.to_inclusive)],
    ).map_err(storage_error)?;
    Ok(())
}

/// The fenced caller asserts the exact SM claim before entering this helper.
/// Lock the source row so payload allocation and its wrapping sequence watermark
/// commit together, without replacing any rows a promotion or scrub retired.
pub(crate) fn append_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stanza: PersistedUnackedStanza,
) -> Result<PromotionAppendOutcome, SmPersistenceError> {
    let sql = "SELECT outbound_count, max_resume_secs, max_resume_duration_ms \
            FROM sm_sessions WHERE stream_id = ?";
    let mut rows = tx
        .query(sql, waddle_db::db_params![stanza.stream_id.as_str()])
        .map_err(storage_error)?;
    let row = rows
        .next_row()
        .ok_or_else(|| storage_error("Promotion inventory is missing"))?;
    let outbound =
        u32::try_from(row.get::<i64>(0).map_err(storage_error)?).map_err(storage_error)?;
    let resume: Option<i64> = row.get(1).map_err(storage_error)?;
    let duration: i64 = row.get(2).map_err(storage_error)?;
    if resume != Some(0) || duration != 0 {
        return Err(storage_error("Promotion inventory must be non-resumable"));
    }
    drop(rows);
    let distance = stanza.sequence.wrapping_sub(outbound);
    if distance == 0 || distance >= (1_u32 << 31) {
        let mut rows = tx
            .query(
                &format!("SELECT stream_id, sequence, stanza_xml, original_receipt_at_ms, ingress_receipts, {provenance} \
             FROM sm_unacked WHERE stream_id = ? AND sequence = ?", provenance = crate::sm_persistence::codec::bounded_provenance_projection("provenance")),
                waddle_db::db_params![stanza.stream_id.as_str(), i64::from(stanza.sequence)],
            )
                .map_err(storage_error)?;
        let Some(row) = rows.next_row() else {
            return Ok(PromotionAppendOutcome::Retired);
        };
        let existing = super::codec::decode_unacked(&row)?;
        if existing.stanza.to_element() != stanza.stanza.to_element()
            || existing.original_receipt_at.timestamp_millis()
                != stanza.original_receipt_at.timestamp_millis()
            || existing.ingress_receipts != stanza.ingress_receipts
            || existing.provenance != stanza.provenance
        {
            return Err(SmPersistenceError::PromotionSequenceConflict {
                stream_id: stanza.stream_id,
                sequence: stanza.sequence,
            });
        }
        return Ok(PromotionAppendOutcome::AlreadyRecorded);
    }
    let xml = stanza.stanza.to_storage().into_owned();
    let inserted = tx.execute(
        "INSERT INTO sm_unacked (stream_id, sequence, stanza_xml, original_receipt_at_ms, ingress_receipts, provenance) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (stream_id, sequence) DO NOTHING",
        waddle_db::db_params![stanza.stream_id.as_str(), i64::from(stanza.sequence), xml,
            stanza.original_receipt_at.timestamp_millis(),
            super::codec::encode_ingress_receipts(&stanza.ingress_receipts), stanza.provenance.encode()],
    )  .map_err(storage_error)?;
    if inserted != 1 {
        return Err(SmPersistenceError::PromotionSequenceConflict {
            stream_id: stanza.stream_id,
            sequence: stanza.sequence,
        });
    }
    tx.execute(
        "UPDATE sm_sessions SET outbound_count = ? WHERE stream_id = ?",
        waddle_db::db_params![i64::from(stanza.sequence), stanza.stream_id.as_str()],
    )
    .map_err(storage_error)?;
    Ok(PromotionAppendOutcome::Appended)
}
