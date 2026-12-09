use jid::BareJid;

use crate::{db_params, DatabaseError, Transaction, WriteTransaction};

const NEXT_ITEM_SEQ_SQL: &str = "SELECT COALESCE(MAX(seq), 0) + 1 FROM pubsub_items";

const PUT_ITEM_SQL: &str = r#"
        INSERT INTO pubsub_items (
            owner_jid, node_name, item_id, payload_xml, publisher_jid, published_at_ms
        )
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(owner_jid, node_name, item_id) DO UPDATE SET
            seq = ?,
            payload_xml = excluded.payload_xml,
            publisher_jid = excluded.publisher_jid,
            published_at_ms = excluded.published_at_ms
        "#;

const DELETE_ITEM_SQL: &str =
    "DELETE FROM pubsub_items WHERE owner_jid = ? AND node_name = ? AND item_id = ?";

const ENFORCE_MAX_ITEMS_SQL: &str = r#"
            DELETE FROM pubsub_items
            WHERE owner_jid = ? AND node_name = ?
              AND seq NOT IN (
                  SELECT seq FROM pubsub_items
                  WHERE owner_jid = ? AND node_name = ?
                  ORDER BY seq DESC
                  LIMIT ?
              )
            RETURNING item_id
            "#;

/// [`put_item_tx`] as a writer command.
pub fn put_item_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &BareJid,
    node_name: &str,
    item_id: &str,
    payload_xml: Option<String>,
    publisher_jid: Option<String>,
    published_at_ms: i64,
) -> Result<u64, DatabaseError> {
    let next_seq = next_item_seq_in_write(tx)?;
    tx.execute(
        PUT_ITEM_SQL,
        db_params![
            owner.as_str(),
            node_name,
            item_id,
            payload_xml,
            publisher_jid,
            published_at_ms,
            next_seq,
        ],
    )
}

/// [`next_item_seq_tx`] as a writer command.
pub fn next_item_seq_in_write(tx: &mut WriteTransaction<'_, '_>) -> Result<i64, DatabaseError> {
    Ok(match tx.query_one(NEXT_ITEM_SEQ_SQL, ())? {
        Some(row) => row.get::<i64>(0)?,
        None => 1,
    })
}

/// [`delete_item_tx`] as a writer command.
pub fn delete_item_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &BareJid,
    node_name: &str,
    item_id: &str,
) -> Result<bool, DatabaseError> {
    Ok(tx.execute(
        DELETE_ITEM_SQL,
        db_params![owner.as_str(), node_name, item_id],
    )? > 0)
}

/// [`enforce_max_items_tx`] as a writer command.
pub fn enforce_max_items_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &BareJid,
    node_name: &str,
    max_items: u32,
) -> Result<Vec<String>, DatabaseError> {
    if max_items == 0 || max_items == u32::MAX {
        return Ok(Vec::new());
    }
    let mut rows = tx.query(
        ENFORCE_MAX_ITEMS_SQL,
        db_params![
            owner.to_string(),
            node_name,
            owner.to_string(),
            node_name,
            max_items,
        ],
    )?;
    let mut evicted_item_ids = Vec::new();
    while let Some(row) = rows.next_row() {
        evicted_item_ids.push(row.get(0)?);
    }
    Ok(evicted_item_ids)
}

pub async fn put_item_tx(
    tx: &mut Transaction<'_>,
    owner: &BareJid,
    node_name: &str,
    item_id: &str,
    payload_xml: Option<String>,
    publisher_jid: Option<String>,
    published_at_ms: i64,
) -> Result<u64, DatabaseError> {
    let next_seq = next_item_seq_tx(tx).await?;
    tx.execute(
        PUT_ITEM_SQL,
        db_params![
            owner.as_str(),
            node_name,
            item_id,
            payload_xml,
            publisher_jid,
            published_at_ms,
            next_seq,
        ],
    )
    .await
}

/// The `seq` a republished item takes so it sorts as the newest. The
/// writer holds the database's one write transaction, so nothing else
/// takes it first. (`excluded.seq` is NULL for the auto-assigned key on
/// Turso, and a subquery is not allowed in `DO UPDATE SET`.)
pub async fn next_item_seq_tx(tx: &mut Transaction<'_>) -> Result<i64, DatabaseError> {
    let mut rows = tx.query(NEXT_ITEM_SEQ_SQL, ()).await?;
    let seq = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 1,
    };
    Ok(seq)
}

pub async fn delete_item_tx(
    tx: &mut Transaction<'_>,
    owner: &BareJid,
    node_name: &str,
    item_id: &str,
) -> Result<bool, DatabaseError> {
    Ok(tx
        .execute(
            DELETE_ITEM_SQL,
            db_params![owner.as_str(), node_name, item_id],
        )
        .await?
        > 0)
}

pub async fn enforce_max_items_tx(
    tx: &mut Transaction<'_>,
    owner: &BareJid,
    node_name: &str,
    max_items: u32,
) -> Result<Vec<String>, DatabaseError> {
    if max_items == 0 || max_items == u32::MAX {
        return Ok(Vec::new());
    }
    let mut rows = tx
        .query(
            ENFORCE_MAX_ITEMS_SQL,
            db_params![
                owner.to_string(),
                node_name,
                owner.to_string(),
                node_name,
                max_items,
            ],
        )
        .await?;
    let mut evicted_item_ids = Vec::new();
    while let Some(row) = rows.next().await? {
        evicted_item_ids.push(row.get(0)?);
    }
    Ok(evicted_item_ids)
}
