use super::{
    discard_database_error, gc_retained_child_sql, gc_retained_child_sql_in_write, DateTime,
    IngressSubstrateError, MessageKey, Utc,
};
use crate::db::WriteTransaction;
use crate::ingress_substrate::EnteredTransaction;

/// Invalidate only while holding the canonical row lock; this is scheduling
/// state, separate from the executor's terminal receipt proof.
pub(crate) async fn invalidate_retention(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    invalidate_retention_in_prepared_transaction(tx, message_key).await
}

pub(crate) async fn invalidate_retention_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    tx.execute(
        INVALIDATE_RETENTION_SQL,
        crate::db_params![message_key.to_storage().to_string()],
    )
    .await
    .map_err(discard_database_error)?;
    Ok(())
}

/// [`invalidate_retention`] inside a synchronous write closure.
pub(crate) fn invalidate_retention_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    tx.execute(
        INVALIDATE_RETENTION_SQL,
        crate::db_params![message_key.to_storage().to_string()],
    )
    .map_err(discard_database_error)?;
    Ok(())
}

const INVALIDATE_RETENTION_SQL: &str =
    "UPDATE ingress_messages SET retention_eligible_at = NULL WHERE message_key = ?";

/// Start the tail only when every canonical obligation, descendant and SM
/// reference has settled. Caller holds the canonical lock through commit.
pub(crate) async fn refresh_retention(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    now: DateTime<Utc>,
) -> Result<(), IngressSubstrateError> {
    let query = gc_retained_child_sql(tx, REFRESH_RETENTION_SQLITE)
        .await
        .map_err(discard_database_error)?;
    tx.execute(&query, refresh_retention_params(message_key, now))
        .await
        .map_err(discard_database_error)?;
    Ok(())
}

/// [`refresh_retention`] inside a synchronous write closure: the same two
/// statements in the same order.
pub(crate) fn refresh_retention_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message_key: MessageKey,
    now: DateTime<Utc>,
) -> Result<(), IngressSubstrateError> {
    let query = gc_retained_child_sql_in_write(tx, REFRESH_RETENTION_SQLITE)
        .map_err(discard_database_error)?;
    tx.execute(&query, refresh_retention_params(message_key, now))
        .map_err(discard_database_error)?;
    Ok(())
}

fn refresh_retention_params(message_key: MessageKey, now: DateTime<Utc>) -> Vec<crate::db::Value> {
    crate::db_params![now.to_rfc3339(), message_key.to_storage().to_string()]
}

const REFRESH_RETENTION_SQLITE: &str = r#"
    UPDATE ingress_messages AS m
    SET retention_eligible_at = CASE WHEN m.terminal_at IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM ingress_sm_refs r WHERE r.message_key = m.message_key)
      AND NOT EXISTS (SELECT 1 FROM ingress_owner_rejections owner_child WHERE owner_child.source_message_key = m.message_key
          AND (m.owner_decision IS NULL OR m.owner_decision <> 2))
      AND (m.owner_decision IS NULL OR m.owner_decision <> 2 OR EXISTS
          (SELECT 1 FROM ingress_owner_rejections owner_child WHERE owner_child.source_message_key = m.message_key))
      AND NOT (m.source_binding_version IS NOT NULL AND (m.owner_decision IS NULL OR m.owner_decision = 0)
        AND EXISTS (SELECT 1 FROM ingress_effect_intents owner_intent WHERE owner_intent.message_key = m.message_key AND owner_intent.kind = 12))
      AND NOT EXISTS (SELECT 1 FROM ingress_effect_descendants d WHERE d.message_key = m.message_key AND d.settled_at IS NULL)
      AND NOT EXISTS (SELECT 1 FROM ingress_effect_intents i WHERE i.message_key = m.message_key AND NOT EXISTS (
          SELECT 1 FROM ingress_effect_receipts r WHERE r.message_key = i.message_key AND r.kind = i.kind AND r.semantic_identity_hash = i.semantic_identity_hash))
      THEN COALESCE(m.retention_eligible_at, ?) ELSE NULL END
    WHERE m.message_key = ?
"#;

/// Refresh the same retention proof against the schema attested for this UOW.
pub(crate) async fn refresh_retention_in_prepared_transaction(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
    now: DateTime<Utc>,
) -> Result<(), IngressSubstrateError> {
    refresh_retention(tx, message_key, now).await
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn refresh_retention_with_db_clock(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    refresh_retention_in_prepared_transaction_with_db_clock(tx, message_key).await
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn refresh_retention_in_prepared_transaction_with_db_clock(
    tx: &mut EnteredTransaction<'_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    let mut rows = tx
        .query(DB_CLOCK_SQL, ())
        .await
        .map_err(discard_database_error)?;
    let now = decode_db_clock(rows.next().await.map_err(discard_database_error)?)?;
    drop(rows);
    refresh_retention_in_prepared_transaction(tx, message_key, now).await
}

/// [`refresh_retention_with_db_clock`] inside a synchronous write closure.
pub(crate) fn refresh_retention_with_db_clock_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message_key: MessageKey,
) -> Result<(), IngressSubstrateError> {
    let now = decode_db_clock(
        tx.query_one(DB_CLOCK_SQL, ())
            .map_err(discard_database_error)?,
    )?;
    refresh_retention_in_write(tx, message_key, now)
}

const DB_CLOCK_SQL: &str = "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

fn decode_db_clock(row: Option<crate::db::Row>) -> Result<DateTime<Utc>, IngressSubstrateError> {
    let row = row.ok_or(IngressSubstrateError::InvalidStoredTimestamp)?;
    let value: String = row.get(0).map_err(discard_database_error)?;
    Ok(DateTime::parse_from_rfc3339(&value)
        .map_err(|_| IngressSubstrateError::InvalidStoredTimestamp)?
        .with_timezone(&Utc))
}
