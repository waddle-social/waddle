use crate::db::{Database, Transaction};

use super::ObservationError;

/// Explicit startup initialization. These tables intentionally have no FK to
/// ingress envelope rows: cleanup of an archive source cannot erase pending
/// observation work or a result awaiting durable room publication.
pub async fn initialize_room_observations(db: &Database) -> Result<(), ObservationError> {
    let mut tx = db.begin_immediate().await?;
    apply_room_observation_schema(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn apply_room_observation_schema(tx: &mut Transaction<'_>) -> Result<(), ObservationError> {
    // A database provisioned before observers were keyed by tenant holds the
    // table keyed by plugin alone. Its rows name no tenant and are rebuilt
    // from each tenant's runtime by the startup sync, so the old table is
    // replaced rather than the database refused.
    let mut rows = tx
        .query(
            "SELECT 1 FROM pragma_table_info('extension_room_observers') WHERE name = 'muc_domain'",
            (),
        )
        .await?;
    let keyed_by_tenant = rows.next().await?.is_some();
    drop(rows);
    if !keyed_by_tenant {
        tx.execute("DROP TABLE IF EXISTS extension_room_observers", ())
            .await?;
    }
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_observers (
    muc_domain TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    scope_json TEXT NOT NULL,
    max_concurrent BIGINT NOT NULL,
    PRIMARY KEY (muc_domain, plugin_id)
)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_sources (
    source_key TEXT PRIMARY KEY,
    room_jid TEXT NOT NULL,
    sender_jid TEXT NOT NULL,
    root_stanza_id TEXT NOT NULL,
    revision_stanza_id TEXT NOT NULL,
    root_origin_id TEXT,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    retracted BIGINT NOT NULL DEFAULT 0,
    captured_at_ms BIGINT NOT NULL DEFAULT 0,
    UNIQUE (room_jid, root_stanza_id)
)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_source_revisions (
    room_jid TEXT NOT NULL,
    room_stanza_id TEXT NOT NULL,
    source_key TEXT NOT NULL,
    PRIMARY KEY (room_jid, room_stanza_id)
)"#,
        (),
    )
    .await?;
    // Create publications (and its index) before work so the ShareLock order
    // matches `retention::collect_expired`'s RowExclusiveLock order
    // (publications -> work) and cannot AB-BA deadlock during startup.
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_publications (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL,
    output_index BIGINT NOT NULL,
    source_key TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL,
    settled_at_ms BIGINT NULL,
    UNIQUE (work_id, output_index)
)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE INDEX IF NOT EXISTS extension_room_publications_pending
    ON extension_room_publications(plugin_id, room_jid, status)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_observation_work (
    id TEXT PRIMARY KEY,
    source_key TEXT NOT NULL,
    message_key TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    body TEXT NOT NULL,
    status TEXT NOT NULL,
    attempt BIGINT NOT NULL DEFAULT 0,
    due_at_ms BIGINT NOT NULL,
    lease_id TEXT,
    lease_until_ms BIGINT,
    lease_node_id TEXT,
    lease_node_incarnation TEXT,
    terminal_category TEXT,
    usage_json TEXT,
    settled_at_ms BIGINT NULL,
    UNIQUE (plugin_id, generation, room_jid, source_key, revision)
)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE INDEX IF NOT EXISTS extension_room_observation_work_due
    ON extension_room_observation_work(plugin_id, room_jid, status, due_at_ms)"#,
        (),
    )
    .await?;
    tx.execute(
        r#"CREATE TABLE IF NOT EXISTS extension_room_observation_receipts (
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    room_jid TEXT NOT NULL,
    message_key TEXT NOT NULL,
    category TEXT NOT NULL,
    recorded_at_ms BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (plugin_id, generation, room_jid, message_key)
)"#,
        (),
    )
    .await?;
    Ok(())
}
