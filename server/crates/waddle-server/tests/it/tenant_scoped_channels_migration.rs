//! Version 2 scopes the channel catalog by tenant: a database at v1 keeps its
//! rows, marked as naming no tenant (`'default'`) until startup assigns them
//! to the default tenant's domain, and another tenant may reuse their ids.

use sqlx::PgPool;
use waddle_server::db::{
    migration_checksum, Database, DatabaseConfig, DatabaseDriver, Migration, MigrationRunner,
    INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION, TENANT_SCOPED_EXTENSIONS_VERSION,
    TENANT_SCOPED_TUPLES_VERSION,
};

const V1_DESCRIPTION: &str = "initial schema v1";
const V1_SQLITE: &str = include_str!("../../sql/v1/sqlite.sql");
const V1_POSTGRES: &str = include_str!("../../sql/v1/postgres.sql");

/// The v1 catalog entry exactly as the deployment catalog records it.
fn v1_entry() -> Migration {
    Migration {
        version: INITIAL_SCHEMA_VERSION,
        description: V1_DESCRIPTION.to_string(),
        sql_sqlite: V1_SQLITE,
        sql_postgres: V1_POSTGRES,
    }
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

async fn execute(db: &Database, sql: &str) {
    db.guard()
        .await
        .expect("guard")
        .execute(sql, ())
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Rows a v1 deployment holds: two channels, a message in one, and that
/// message's attachment and reaction.
async fn seed_v1_rows(db: &Database) {
    for statement in [
        "INSERT INTO channels (id, name, description, channel_type, position, is_default, members_only, public_room, federated) VALUES ('chat', 'Chat', 'General member chat', 'text', 0, 1, 0, 1, 1)",
        "INSERT INTO channels (id, name, channel_type, position) VALUES ('announcements', 'Announcements', 'announcement', 1)",
        "INSERT INTO messages (id, channel_id, author_jid, content) VALUES ('m1', 'chat', 'alice@waddle.social', 'hello')",
        "INSERT INTO messages (id, channel_id, author_jid, content) VALUES ('m2', 'announcements', 'alice@waddle.social', 'news')",
        "INSERT INTO attachments (id, message_id, filename, content_type, size_bytes, storage_key) VALUES ('a1', 'm1', 'f.txt', 'text/plain', 1, 'k')",
        "INSERT INTO reactions (message_id, user_jid, emoji) VALUES ('m1', 'bob@waddle.social', 'x')",
    ] {
        execute(db, statement).await;
    }
}

/// What version 2 promises of a database that held [`seed_v1_rows`].
async fn assert_v2_catalog(db: &Database) {
    // Existing rows keep every column and name no tenant yet.
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'default' AND id = 'chat' AND name = 'Chat' \
             AND description = 'General member chat' AND channel_type = 'text' AND position = 0 \
             AND is_default = 1 AND members_only = 0 AND public_room = 1 AND federated = 1"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'default' AND id = 'announcements' \
             AND channel_type = 'announcement' AND members_only = 1"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM messages WHERE tenant_id = 'default'"
        )
        .await,
        2
    );
    assert_eq!(count(db, "SELECT COUNT(*) FROM attachments").await, 1);
    assert_eq!(count(db, "SELECT COUNT(*) FROM reactions").await, 1);

    // Assigning the unassigned rows to the default tenant's domain, as
    // startup does, carries their messages along.
    execute(
        db,
        "UPDATE channels SET tenant_id = 'waddle.social' WHERE tenant_id = 'default'",
    )
    .await;
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM messages WHERE tenant_id = 'waddle.social'"
        )
        .await,
        2
    );

    // Another tenant may use the same id; one tenant may not hold it twice.
    execute(
        db,
        "INSERT INTO channels (tenant_id, id, name) VALUES ('rawkode.chat', 'chat', 'Chat')",
    )
    .await;
    assert!(db
        .guard()
        .await
        .expect("guard")
        .execute(
            "INSERT INTO channels (tenant_id, id, name) VALUES ('waddle.social', 'chat', 'Again')",
            ()
        )
        .await
        .is_err());
    // A write that names no tenant, as an older binary writes it, is marked
    // as naming none.
    execute(
        db,
        "INSERT INTO channels (id, name) VALUES ('github-actions', 'GitHub Actions')",
    )
    .await;
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'default' AND id = 'github-actions'"
        )
        .await,
        1
    );
    assert_eq!(
        count(db, "SELECT COUNT(*) FROM channels WHERE id = 'chat'").await,
        2
    );

    // The references still hold: deleting a tenant's channel removes its
    // message and that message's dependants, and leaves the other tenant's
    // channel of the same id.
    execute(
        db,
        "DELETE FROM channels WHERE tenant_id = 'waddle.social' AND id = 'chat'",
    )
    .await;
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'chat'"
        )
        .await,
        0
    );
    assert_eq!(count(db, "SELECT COUNT(*) FROM attachments").await, 0);
    assert_eq!(count(db, "SELECT COUNT(*) FROM reactions").await, 0);
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM channels WHERE tenant_id = 'rawkode.chat'"
        )
        .await,
        1
    );

    assert!(MigrationRunner::single()
        .run(db)
        .await
        .expect("rerun")
        .is_empty());
}

#[tokio::test]
async fn sqlite_v1_rows_become_the_default_tenants_and_ids_are_unique_per_tenant() {
    let db = Database::in_memory("tenant-scoped-channels")
        .await
        .expect("sqlite");
    assert_eq!(
        MigrationRunner::new(vec![v1_entry()])
            .run(&db)
            .await
            .expect("v1"),
        vec![INITIAL_SCHEMA_VERSION]
    );
    seed_v1_rows(&db).await;

    assert_eq!(
        MigrationRunner::single().run(&db).await.expect("v2"),
        vec![
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_v2_catalog(&db).await;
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
}

#[tokio::test]
async fn postgres_v1_rows_become_the_default_tenants_and_ids_are_unique_per_tenant() {
    let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!("skipping: WADDLE_TEST_POSTGRES_URL not set (tenant-scoped channels)");
        return;
    };
    let schema = format!("tenant_channels_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPool::connect(&database_url)
        .await
        .expect("connect PostgreSQL");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .expect("create schema");
    let mut scoped = url::Url::parse(&database_url).expect("PostgreSQL URL");
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let db = Database::from_config(
        "tenant-scoped-channels",
        &DatabaseConfig::new(DatabaseDriver::Postgres, scoped.to_string()),
    )
    .await
    .expect("open schema database");

    // A database left at v1: the v1 template rendered for this schema, as
    // the deployment catalog applies it, recorded under v1's checksum.
    let rendered: &'static str = Box::leak(
        V1_POSTGRES
            .replace("__SCHEMA_QUOTED__", &format!("\"{schema}\""))
            .replace("__SCHEMA_LITERAL__", &format!("'{schema}'"))
            .replace("__SCHEMA__", &schema)
            .into_boxed_str(),
    );
    let at_v1 = MigrationRunner::new(vec![Migration {
        sql_postgres: rendered,
        ..v1_entry()
    }]);
    assert_eq!(
        at_v1.run(&db).await.expect("v1"),
        vec![INITIAL_SCHEMA_VERSION]
    );
    db.guard()
        .await
        .expect("guard")
        .execute(
            "UPDATE _migrations SET checksum = ? WHERE version = ?",
            waddle_server::db_params![
                migration_checksum(&v1_entry(), DatabaseDriver::Postgres),
                INITIAL_SCHEMA_VERSION
            ],
        )
        .await
        .expect("record v1's checksum");
    seed_v1_rows(&db).await;

    assert_eq!(
        MigrationRunner::single().run(&db).await.expect("v2"),
        vec![
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_v2_catalog(&db).await;

    drop(db);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop schema");
    admin.close().await;
}
