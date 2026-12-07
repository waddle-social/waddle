use jid::BareJid;

use crate::{db_params, DatabaseError, Transaction};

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
        r#"
        INSERT INTO pubsub_items (
            owner_jid, node_name, item_id, payload_xml, publisher_jid, published_at_ms
        )
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(owner_jid, node_name, item_id) DO UPDATE SET
            seq = ?,
            payload_xml = excluded.payload_xml,
            publisher_jid = excluded.publisher_jid,
            published_at_ms = excluded.published_at_ms
        "#,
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
    let mut rows = tx
        .query("SELECT COALESCE(MAX(seq), 0) + 1 FROM pubsub_items", ())
        .await?;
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
            "DELETE FROM pubsub_items WHERE owner_jid = ? AND node_name = ? AND item_id = ?",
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
            r#"
            DELETE FROM pubsub_items
            WHERE owner_jid = ? AND node_name = ?
              AND seq NOT IN (
                  SELECT seq FROM pubsub_items
                  WHERE owner_jid = ? AND node_name = ?
                  ORDER BY seq DESC
                  LIMIT ?
              )
            RETURNING item_id
            "#,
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
