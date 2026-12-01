//! Rooms where an extension bot has joined to post.
//!
//! A bot holds a room occupancy only while it posts, so the room's roster
//! cannot say which bots speak there. One row per (room, plugin) records it
//! for the room's XEP-0030 bot listing, written when the bot joins and
//! before anyone sees that join. Uninstall and room destruction delete the
//! rows; a ban filters them on read. Rows are keyed by the tenant of the
//! room (its XMPP account domain, the `tenant_id` of its rows).

use jid::BareJid;
use waddle_extensions::PluginId;

use crate::db::{Database, DatabaseError};

pub(crate) async fn record(
    db: &Database,
    tenant: &str,
    room: &BareJid,
    plugin: &PluginId,
) -> Result<(), DatabaseError> {
    db.guard()
        .await?
        .execute(
            "INSERT INTO extension_bot_rooms (tenant_id, room_jid, plugin_id) VALUES (?, ?, ?) \
             ON CONFLICT (tenant_id, room_jid, plugin_id) DO NOTHING",
            crate::db_params![tenant, room.to_string(), plugin.as_str()],
        )
        .await?;
    Ok(())
}

pub(crate) async fn list(
    db: &Database,
    tenant: &str,
    room: &BareJid,
) -> Result<Vec<PluginId>, DatabaseError> {
    let conn = db.guard().await?;
    let mut rows = conn
        .query(
            "SELECT plugin_id FROM extension_bot_rooms WHERE tenant_id = ? AND room_jid = ? ORDER BY plugin_id",
            crate::db_params![tenant, room.to_string()],
        )
        .await?;
    let mut plugins = Vec::new();
    while let Some(row) = rows.next().await? {
        let plugin: String = row.get(0)?;
        plugins.push(PluginId::try_new(plugin).map_err(|_| {
            DatabaseError::QueryFailed("invalid persisted extension plugin id".to_owned())
        })?);
    }
    Ok(plugins)
}

pub(crate) async fn delete_room(
    db: &Database,
    tenant: &str,
    room: &BareJid,
) -> Result<(), DatabaseError> {
    db.guard()
        .await?
        .execute(
            "DELETE FROM extension_bot_rooms WHERE tenant_id = ? AND room_jid = ?",
            crate::db_params![tenant, room.to_string()],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_once_lists_and_deletes_by_room() {
        let db = Database::in_memory("extension-bot-rooms")
            .await
            .expect("database");
        crate::db::MigrationRunner::global()
            .run(&db)
            .await
            .expect("migrations");
        let room: BareJid = "lobby@muc.example.com".parse().expect("room");
        let other: BareJid = "other@muc.example.com".parse().expect("room");
        let polls = PluginId::try_new("polls").expect("plugin");
        let echo = PluginId::try_new("echo").expect("plugin");
        for (room, plugin) in [
            (&room, &polls),
            (&room, &polls),
            (&room, &echo),
            (&other, &polls),
        ] {
            record(&db, "example.com", room, plugin)
                .await
                .expect("record");
        }
        assert_eq!(
            list(&db, "example.com", &room).await.expect("list"),
            vec![echo, polls.clone()]
        );
        assert!(list(&db, "other.example", &other)
            .await
            .expect("list")
            .is_empty());
        delete_room(&db, "example.com", &room)
            .await
            .expect("delete");
        assert!(list(&db, "example.com", &room)
            .await
            .expect("list")
            .is_empty());
        assert_eq!(
            list(&db, "example.com", &other).await.expect("list"),
            vec![polls]
        );
    }
}
