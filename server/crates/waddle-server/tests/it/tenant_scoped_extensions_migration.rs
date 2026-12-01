//! Version 4 keys extension grants, extension bot rooms and provider webhook
//! deliveries by tenant. A database from before keeps its rows, marked as
//! naming no tenant (`'default'`) until startup assigns them to the default
//! tenant's domain; another tenant may then hold a grant for the same plugin
//! and room, a bot in the same room, or a delivery of the same id.

use sqlx::PgPool;
use waddle_server::db::{
    migration_checksum, Database, DatabaseConfig, DatabaseDriver, Migration, MigrationRunner,
    INITIAL_SCHEMA_VERSION, TENANT_SCOPED_CHANNELS_VERSION, TENANT_SCOPED_EXTENSIONS_VERSION,
    TENANT_SCOPED_TUPLES_VERSION,
};

const V1_DESCRIPTION: &str = "initial schema v1";
const V1_SQLITE: &str = include_str!("../../sql/v1/sqlite.sql");
const V1_POSTGRES: &str = include_str!("../../sql/v1/postgres.sql");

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

async fn rejected(db: &Database, sql: &str) -> bool {
    db.guard()
        .await
        .expect("guard")
        .execute(sql, ())
        .await
        .is_err()
}

/// Rows a deployment held before version 4: an active send grant, an active
/// room grant, a revoked grant, a bot room and a webhook delivery.
async fn seed_extension_rows(db: &Database) {
    for statement in [
        "INSERT INTO extension_grants (grant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-send', 'board', 0, NULL, '2026-01-01T00:00:00Z')",
        "INSERT INTO extension_grants (grant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-room', 'board', 1, 'lounge@muc.waddle.social', '2026-01-01T00:00:00Z')",
        "INSERT INTO extension_grants (grant_id, plugin_id, scope, room_jid, granted_at, revoked_at) VALUES ('g-old', 'board', 0, NULL, '2025-01-01T00:00:00Z', '2025-06-01T00:00:00Z')",
        "INSERT INTO extension_bot_rooms (room_jid, plugin_id) VALUES ('lounge@muc.waddle.social', 'board')",
        "INSERT INTO provider_webhook_deliveries (provider_id, delivery_id, plugin_id, event_type, payload_sha256, status) VALUES ('acme', 'd-1', 'board', 'push', 'abc', 'processed')",
    ] {
        execute(db, statement).await;
    }
}

async fn assert_v4_extensions(db: &Database) {
    // Existing rows keep every column and name no tenant yet.
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM extension_grants WHERE tenant_id = 'default' AND plugin_id = 'board'"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM extension_grants WHERE grant_id = 'g-room' AND scope = 1 \
             AND room_jid = 'lounge@muc.waddle.social' AND revoked_at IS NULL"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM extension_bot_rooms WHERE tenant_id = 'default' \
             AND room_jid = 'lounge@muc.waddle.social' AND plugin_id = 'board'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM provider_webhook_deliveries WHERE tenant_id = 'default' \
             AND provider_id = 'acme' AND delivery_id = 'd-1' AND status = 'processed'"
        )
        .await,
        1
    );

    // Startup assigns them to the default tenant's domain.
    for table in [
        "extension_grants",
        "extension_bot_rooms",
        "provider_webhook_deliveries",
    ] {
        execute(
            db,
            &format!("UPDATE {table} SET tenant_id = 'waddle.social' WHERE tenant_id = 'default'"),
        )
        .await;
    }

    // Another tenant may hold the same grants, bot room and delivery id.
    for statement in [
        "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-send-2', 'rawkode.chat', 'board', 0, NULL, '2026-02-01T00:00:00Z')",
        "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-room-2', 'rawkode.chat', 'board', 1, 'lounge@muc.waddle.social', '2026-02-01T00:00:00Z')",
        "INSERT INTO extension_bot_rooms (tenant_id, room_jid, plugin_id) VALUES ('rawkode.chat', 'lounge@muc.waddle.social', 'board')",
        "INSERT INTO provider_webhook_deliveries (tenant_id, provider_id, delivery_id, plugin_id, event_type, payload_sha256, status) VALUES ('rawkode.chat', 'acme', 'd-1', 'board', 'push', 'abc', 'queued')",
    ] {
        execute(db, statement).await;
    }

    // One tenant may not hold any of them twice.
    for statement in [
        "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-send-3', 'waddle.social', 'board', 0, NULL, '2026-03-01T00:00:00Z')",
        "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES ('g-room-3', 'waddle.social', 'board', 1, 'lounge@muc.waddle.social', '2026-03-01T00:00:00Z')",
        "INSERT INTO extension_bot_rooms (tenant_id, room_jid, plugin_id) VALUES ('waddle.social', 'lounge@muc.waddle.social', 'board')",
        "INSERT INTO provider_webhook_deliveries (tenant_id, provider_id, delivery_id, plugin_id, event_type, payload_sha256, status) VALUES ('waddle.social', 'acme', 'd-1', 'board', 'push', 'abc', 'queued')",
    ] {
        assert!(rejected(db, statement).await, "{statement}");
    }
    // A row that names no tenant is refused rather than given one.
    assert!(
        rejected(
            db,
            "INSERT INTO extension_bot_rooms (room_jid, plugin_id) VALUES ('other@muc.waddle.social', 'board')"
        )
        .await
    );

    assert!(MigrationRunner::single()
        .run(db)
        .await
        .expect("rerun")
        .is_empty());
}

#[tokio::test]
async fn sqlite_extension_rows_become_the_default_tenants_and_are_unique_per_tenant() {
    let db = Database::in_memory("tenant-scoped-extensions")
        .await
        .expect("sqlite");
    assert_eq!(
        MigrationRunner::new(vec![v1_entry()])
            .run(&db)
            .await
            .expect("v1"),
        vec![INITIAL_SCHEMA_VERSION]
    );
    seed_extension_rows(&db).await;
    assert_eq!(
        MigrationRunner::single().run(&db).await.expect("v4"),
        vec![
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_v4_extensions(&db).await;
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%_tenant_scoped'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
             AND name = 'idx_provider_webhook_deliveries_status'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn postgres_extension_rows_become_the_default_tenants_and_are_unique_per_tenant() {
    let Some(database_url) = waddle_ws_test_support::require_test_postgres_url() else {
        eprintln!("skipping: WADDLE_TEST_POSTGRES_URL not set (tenant-scoped extensions)");
        return;
    };
    let schema = format!("tenant_extensions_{}", uuid::Uuid::new_v4().simple());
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
        "tenant-scoped-extensions",
        &DatabaseConfig::new(DatabaseDriver::Postgres, scoped.to_string()),
    )
    .await
    .expect("open schema database");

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
    seed_extension_rows(&db).await;

    assert_eq!(
        MigrationRunner::single().run(&db).await.expect("v4"),
        vec![
            TENANT_SCOPED_CHANNELS_VERSION,
            TENANT_SCOPED_TUPLES_VERSION,
            TENANT_SCOPED_EXTENSIONS_VERSION
        ]
    );
    assert_v4_extensions(&db).await;

    drop(db);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop schema");
    admin.close().await;
}
