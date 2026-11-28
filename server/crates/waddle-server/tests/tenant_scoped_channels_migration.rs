//! Version 2 scopes the channel catalog by tenant: a database at v1 keeps its
//! rows, marked as naming no tenant (`'default'`) until startup assigns them
//! to the default tenant's domain, and another tenant may reuse their ids.

use waddle_server::db::{
    Database, Migration, MigrationRunner, INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION,
};

/// The catalog as a v1 deployment ran it, so a database is left at v1.
fn v1_only() -> MigrationRunner {
    MigrationRunner::new(vec![Migration {
        version: INITIAL_SCHEMA_VERSION,
        description: "initial schema v1".to_string(),
        sql_sqlite: include_str!("../sql/v1/sqlite.sql"),
        sql_postgres: include_str!("../sql/v1/postgres.sql"),
    }])
}

async fn count(db: &Database, sql: &str) -> i64 {
    let conn = db.guard().await.expect("guard");
    let mut rows = conn.query(sql, ()).await.expect("count query");
    rows.next()
        .await
        .expect("row")
        .expect("count row")
        .get::<i64>(0)
        .expect("count")
}

#[tokio::test]
async fn sqlite_v1_rows_become_the_default_tenants_and_ids_are_unique_per_tenant() {
    let db = Database::in_memory("tenant-scoped-channels")
        .await
        .expect("sqlite");
    assert_eq!(
        v1_only().run(&db).await.expect("v1"),
        vec![INITIAL_SCHEMA_VERSION]
    );
    {
        let conn = db.guard().await.expect("guard");
        for statement in [
            "INSERT INTO channels (id, name, description, channel_type, position, is_default, members_only, public_room, federated) VALUES ('chat', 'Chat', 'General member chat', 'text', 0, 1, 0, 1, 1)",
            "INSERT INTO channels (id, name, channel_type, position) VALUES ('announcements', 'Announcements', 'announcement', 1)",
            "INSERT INTO messages (id, channel_id, author_jid, content) VALUES ('m1', 'chat', 'alice@waddle.social', 'hello')",
            "INSERT INTO attachments (id, message_id, filename, content_type, size_bytes, storage_key) VALUES ('a1', 'm1', 'f.txt', 'text/plain', 1, 'k')",
            "INSERT INTO reactions (message_id, user_jid, emoji) VALUES ('m1', 'bob@waddle.social', 'x')",
        ] {
            conn.execute(statement, ()).await.expect("seed v1 rows");
        }
    }

    assert_eq!(
        MigrationRunner::single().run(&db).await.expect("v2"),
        vec![TENANT_SCOPED_CHANNELS_VERSION]
    );

    // Existing rows keep every column and belong to the default tenant.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'default' AND id = 'chat' AND name = 'Chat' \
             AND description = 'General member chat' AND channel_type = 'text' AND position = 0 \
             AND is_default = 1 AND members_only = 0 AND public_room = 1 AND federated = 1"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'default' AND id = 'announcements' \
             AND channel_type = 'announcement' AND members_only = 1"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM messages WHERE tenant_id = 'default' AND channel_id = 'chat'"
        )
        .await,
        1
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attachments").await, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM reactions").await, 1);

    // Another tenant may use the same id; one tenant may not hold it twice.
    {
        let conn = db.guard().await.expect("guard");
        conn.execute(
            "INSERT INTO channels (tenant_id, id, name) VALUES ('rawkode.chat', 'chat', 'Chat')",
            (),
        )
        .await
        .expect("another tenant's chat");
        assert!(conn
            .execute(
                "INSERT INTO channels (id, name) VALUES ('chat', 'Again')",
                ()
            )
            .await
            .is_err());
        // A write that names no tenant, as an older binary writes it, is
        // marked as naming none.
        conn.execute(
            "INSERT INTO channels (id, name) VALUES ('github-actions', 'GitHub Actions')",
            (),
        )
        .await
        .expect("default-tenant write without a tenant id");
    }
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM channels WHERE id = 'chat'").await,
        2
    );

    // The rebuilt references still hold: deleting the default tenant's
    // channel removes its message and that message's dependants, and leaves
    // the other tenant's channel.
    {
        let conn = db.guard().await.expect("guard");
        conn.execute(
            "DELETE FROM channels WHERE tenant_id = 'default' AND id = 'chat'",
            (),
        )
        .await
        .expect("delete the default tenant's chat");
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM messages").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attachments").await, 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM reactions").await, 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'rawkode.chat'"
        )
        .await,
        1
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check").await,
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN \
             ('channels_tenant_scoped', 'messages_tenant_scoped', 'attachments_v2_stash', 'reactions_v2_stash')"
        )
        .await,
        0
    );

    assert!(MigrationRunner::single()
        .run(&db)
        .await
        .expect("rerun")
        .is_empty());
}
