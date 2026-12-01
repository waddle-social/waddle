use super::RoomEffectOutboxError;
use crate::db::ConnectionGuard;
use crate::db::{Database, DatabaseDriver};

pub(super) async fn initialize(db: &Database) -> Result<(), RoomEffectOutboxError> {
    match db.driver() {
        DatabaseDriver::Sqlite => sqlite(db).await,
    }
}

async fn sqlite(db: &Database) -> Result<(), RoomEffectOutboxError> {
    let connection = db.guard().await?;
    connection.execute("CREATE TABLE IF NOT EXISTS clustering_muc_room_effects (lifecycle_id TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision >= 1), ordinal INTEGER NOT NULL CHECK (ordinal >= 0), room_jid TEXT NOT NULL CHECK (room_jid <> ''), kind TEXT NOT NULL CHECK (kind <> ''), terminal BOOLEAN NOT NULL, payload_json TEXT NOT NULL, available_at_ms INTEGER NOT NULL, superseded BOOLEAN NOT NULL DEFAULT FALSE, origin_instance_id TEXT NOT NULL, producing_node TEXT NOT NULL, lease_token TEXT NULL, leased_at_ms INTEGER NULL, attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT NULL, created_at_ms INTEGER NOT NULL, unowned_since_ms INTEGER NULL, PRIMARY KEY (lifecycle_id, revision, ordinal))", ()).await?;
    if !sqlite_column_present(&connection, "unowned_since_ms").await? {
        connection
            .execute(
                "ALTER TABLE clustering_muc_room_effects ADD COLUMN unowned_since_ms INTEGER",
                (),
            )
            .await?;
    }
    connection.execute("CREATE INDEX IF NOT EXISTS clustering_muc_room_effects_due_idx ON clustering_muc_room_effects (available_at_ms, lifecycle_id)", ()).await?;
    Ok(())
}

async fn sqlite_column_present(
    connection: &ConnectionGuard,
    column: &str,
) -> Result<bool, RoomEffectOutboxError> {
    let mut rows = connection
        .query("PRAGMA table_info(clustering_muc_room_effects)", ())
        .await?;
    while let Some(row) = rows.next().await? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}
