use std::path::Path;

use sqlx::sqlite::SqlitePool;
use sqlx::Row;

use crate::mam::storage::MamStorageError;

pub(super) const SELECT_COLUMNS: &str =
    "id, room_jid, timestamp, from_jid, to_jid, body, stanza_id, thread_id, reply_to_id, reply_to_jid, origin_id, message_type, stanza_xml, rich_payload, nickname_generation, parent_thread_id, archive_seq";

// RFC 6121 §5.2.3 / XEP-0313 §3: `body` is nullable here. NULL means
// no `<body>` element on the archived stanza; the empty string means
// an empty `<body></body>` element. Earlier schemas had `body TEXT NOT
// NULL` and collapsed both via `.unwrap_or_default()` in the
// projection, losing the distinction.
//
// RFC 6121 §5.2.2 ("Type Attribute"): "If absent, the message is
// implicitly of type `normal`." The column DEFAULT is `'normal'` to
// match. Pre-#228 commit 8 the default was `'chat'`, mirroring the
// removed `default_message_type() = "chat"` helper — a latent
// conformance bug. Production rows always bind an explicit value
// (the typed `MessageType` field on `ArchivedMessage`); the column
// DEFAULT only fires for direct INSERTs that omit the column, but
// fixing it removes the schema-level mismatch.
const SQLITE_MAM_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS mam_messages (
    id TEXT PRIMARY KEY,
    room_jid TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    from_jid TEXT NOT NULL,
    to_jid TEXT NOT NULL,
    body TEXT,
    stanza_id TEXT,
    thread_id TEXT,
    reply_to_id TEXT,
    reply_to_jid TEXT,
    origin_id TEXT,
    message_type TEXT NOT NULL DEFAULT 'normal',
    stanza_xml TEXT,
    rich_payload TEXT,
    nickname_generation INTEGER,
    parent_thread_id TEXT,
    archive_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_mam_room_timestamp
    ON mam_messages(room_jid, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_mam_room_sender
    ON mam_messages(room_jid, from_jid, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_mam_room_id
    ON mam_messages(room_jid, id);
CREATE INDEX IF NOT EXISTS idx_mam_room_thread
    ON mam_messages(room_jid, thread_id, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_mam_room_reply_to
    ON mam_messages(room_jid, reply_to_id, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_mam_room_origin
    ON mam_messages(room_jid, origin_id);
CREATE INDEX IF NOT EXISTS idx_mam_room_stanza
    ON mam_messages(room_jid, stanza_id);
"#;

// Only incomplete archives are reranked; an interrupted backfill is safe to repeat.
const ARCHIVE_ORDINAL_BACKFILL: &str = r#"
UPDATE mam_messages SET archive_seq = ranked.rn
FROM (
    SELECT id, ROW_NUMBER() OVER (PARTITION BY room_jid ORDER BY timestamp ASC, id ASC) AS rn
    FROM mam_messages
    WHERE room_jid IN (SELECT DISTINCT room_jid FROM mam_messages WHERE archive_seq IS NULL)
) AS ranked
WHERE mam_messages.id = ranked.id
"#;

const ARCHIVE_ORDINAL_INDEX: &str =
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_mam_room_archive_seq ON mam_messages(room_jid, archive_seq)";

const SQLITE_ARCHIVE_SEQUENCES: &str = r#"
CREATE TABLE IF NOT EXISTS mam_archive_sequences (
    archive_jid TEXT PRIMARY KEY,
    next_seq INTEGER NOT NULL
);
"#;

const SQLITE_SEED_ARCHIVE_SEQUENCES: &str = r#"
INSERT INTO mam_archive_sequences (archive_jid, next_seq)
SELECT room_jid, MAX(archive_seq) FROM mam_messages GROUP BY room_jid
ON CONFLICT (archive_jid) DO UPDATE
SET next_seq = MAX(mam_archive_sequences.next_seq, excluded.next_seq)
"#;

const SQLITE_MAM_ORIGIN_DEDUP_INDEXES: &str = r#"
DROP INDEX IF EXISTS idx_mam_origin_groupchat_unique;
DROP INDEX IF EXISTS idx_mam_origin_direct_unique;
DROP INDEX IF EXISTS idx_mam_origin_groupchat_content_unique;
DROP INDEX IF EXISTS idx_mam_origin_groupchat_candidates;
DROP INDEX IF EXISTS idx_mam_origin_groupchat_sender_content_unique;
DROP INDEX IF EXISTS idx_mam_origin_direct_content_unique;
"#;

pub(super) fn ensure_sqlite_parent_dir(database_url: &str) -> Result<(), MamStorageError> {
    let Some(path) = sqlite_database_path(database_url) else {
        return Ok(());
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            MamStorageError::Database(format!("failed to create sqlite parent directory: {error}"))
        })?;
    }

    Ok(())
}

pub(super) fn is_in_memory_sqlite(database_url: &str) -> bool {
    matches!(
        database_url
            .strip_prefix("sqlite://")
            .or_else(|| database_url.strip_prefix("sqlite:")),
        Some(path) if path.starts_with(":memory:")
    )
}

fn sqlite_database_path(database_url: &str) -> Option<&Path> {
    let path = database_url
        .strip_prefix("sqlite://")
        .or_else(|| database_url.strip_prefix("sqlite:"))?;
    if path.is_empty() || path.starts_with(":memory:") || path.starts_with("file:") {
        return None;
    }
    Some(Path::new(path))
}

async fn execute_sqlite_batch(pool: &SqlitePool, sql: &str) -> Result<(), MamStorageError> {
    for statement in sql
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
    {
        sqlx::query(statement).execute(pool).await?;
    }
    Ok(())
}

async fn ensure_sqlite_column(
    pool: &SqlitePool,
    column: &str,
    column_type: &str,
) -> Result<(), MamStorageError> {
    let columns = sqlx::query("PRAGMA table_info(mam_messages)")
        .fetch_all(pool)
        .await?;
    let exists = columns.iter().any(|row| {
        row.try_get::<String, _>("name")
            .is_ok_and(|name| name == column)
    });
    if !exists {
        let sql = format!("ALTER TABLE mam_messages ADD COLUMN {column} {column_type}");
        sqlx::query(&sql).execute(pool).await?;
    }
    Ok(())
}

async fn sqlite_column_is_nullable(
    pool: &SqlitePool,
    column: &str,
) -> Result<bool, MamStorageError> {
    let columns = sqlx::query("PRAGMA table_info(mam_messages)")
        .fetch_all(pool)
        .await?;
    Ok(columns.iter().any(|row| {
        row.try_get::<String, _>("name")
            .is_ok_and(|name| name == column)
            && row.try_get::<i64, _>("notnull").unwrap_or(0) == 0
    }))
}

pub(super) async fn ensure_sqlite_schema(pool: &SqlitePool) -> Result<(), MamStorageError> {
    execute_sqlite_batch(pool, SQLITE_MAM_SCHEMA).await?;
    ensure_sqlite_column(pool, "rich_payload", "TEXT").await?;
    ensure_sqlite_column(pool, "stanza_xml", "TEXT").await?;
    ensure_sqlite_column(pool, "nickname_generation", "INTEGER").await?;
    ensure_sqlite_column(pool, "parent_thread_id", "TEXT").await?;
    execute_sqlite_batch(pool, SQLITE_MAM_ORIGIN_DEDUP_INDEXES).await?;
    // SQLite has no DROP COLUMN IF EXISTS; inspect the schema first.
    for column in ["origin_dedup_sender_scope", "origin_dedup_fingerprint"] {
        let columns = sqlx::query("PRAGMA table_info(mam_messages)")
            .fetch_all(pool)
            .await?;
        if columns
            .iter()
            .any(|row| row.get::<String, _>("name") == column)
        {
            sqlx::query(&format!("ALTER TABLE mam_messages DROP COLUMN {column}"))
                .execute(pool)
                .await?;
        }
    }
    // Add the nullable ordinal first so historical rows can be ranked. SQLite
    // cannot alter column nullability: after backfill, the atomic rebuild
    // enforces archive_seq NOT NULL and also relaxes legacy body NOT NULL.
    ensure_sqlite_column(pool, "archive_seq", "INTEGER").await?;
    execute_sqlite_batch(pool, SQLITE_ARCHIVE_SEQUENCES).await?;
    // Fresh tables declare the column NOT NULL; only a legacy table whose
    // ordinal column is still nullable needs the one-time rank backfill.
    if sqlite_column_is_nullable(pool, "archive_seq").await? {
        sqlx::query(ARCHIVE_ORDINAL_BACKFILL).execute(pool).await?;
        sqlx::query(SQLITE_SEED_ARCHIVE_SEQUENCES)
            .execute(pool)
            .await?;
    }
    ensure_sqlite_table_shape(pool).await?;
    sqlx::query(ARCHIVE_ORDINAL_INDEX).execute(pool).await?;
    Ok(())
}

async fn ensure_sqlite_table_shape(pool: &SqlitePool) -> Result<(), MamStorageError> {
    let columns = sqlx::query("PRAGMA table_info(mam_messages)")
        .fetch_all(pool)
        .await?;
    let body_is_not_null = columns.iter().any(|row| {
        let name: String = match row.try_get("name") {
            Ok(value) => value,
            Err(_) => return false,
        };
        if name != "body" {
            return false;
        }
        // `PRAGMA table_info` reports `notnull` as an integer (1 = NOT NULL).
        let notnull: i64 = row.try_get("notnull").unwrap_or(0);
        notnull != 0
    });
    let ordinal_is_not_null = columns.iter().any(|row| {
        row.get::<String, _>("name") == "archive_seq" && row.get::<i64, _>("notnull") != 0
    });
    if !body_is_not_null && ordinal_is_not_null {
        return Ok(());
    }
    // SQLite table rebuild: copy → drop → rename, all inside a
    // single transaction on a single pool-acquired connection. The
    // pool-per-statement path (`execute_sqlite_batch`) lets WAL
    // visibility race so a later `RENAME` connection can still see
    // the soon-to-be-dropped `mam_messages` table, producing
    // `SQLITE_ERROR: there is already another table or index with
    // this name`. The transaction also makes the rebuild atomic —
    // a crash mid-rebuild leaves the legacy table intact.
    //
    // No `PRAGMA foreign_keys=OFF` needed — `mam_messages` has no
    // foreign keys defined in this codebase.
    let mut tx = pool.begin().await?;
    for statement in [
        r#"CREATE TABLE mam_messages__new (
            id TEXT PRIMARY KEY,
            room_jid TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            from_jid TEXT NOT NULL,
            to_jid TEXT NOT NULL,
            body TEXT,
            stanza_id TEXT,
            thread_id TEXT,
            reply_to_id TEXT,
            reply_to_jid TEXT,
            origin_id TEXT,
            message_type TEXT NOT NULL DEFAULT 'normal',
            stanza_xml TEXT,
            rich_payload TEXT,
            nickname_generation INTEGER,
            parent_thread_id TEXT,
            archive_seq INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )"#,
        r#"INSERT INTO mam_messages__new
            SELECT id, room_jid, timestamp, from_jid, to_jid, body,
                   stanza_id, thread_id, reply_to_id, reply_to_jid,
                   origin_id, message_type, stanza_xml, rich_payload,
                   nickname_generation, parent_thread_id, archive_seq, created_at
            FROM mam_messages"#,
        "DROP TABLE mam_messages",
        "ALTER TABLE mam_messages__new RENAME TO mam_messages",
        // Indexes were dropped with the old table; recreate them.
        "CREATE INDEX IF NOT EXISTS idx_mam_room_timestamp ON mam_messages(room_jid, timestamp DESC)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_sender ON mam_messages(room_jid, from_jid, timestamp DESC)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_id ON mam_messages(room_jid, id)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_thread ON mam_messages(room_jid, thread_id, timestamp DESC)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_reply_to ON mam_messages(room_jid, reply_to_id, timestamp DESC)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_origin ON mam_messages(room_jid, origin_id)",
        "CREATE INDEX IF NOT EXISTS idx_mam_room_stanza ON mam_messages(room_jid, stanza_id)",
        ARCHIVE_ORDINAL_INDEX,
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

// "waddmam1"

#[cfg(test)]
mod cutover_tests {
    use super::*;

    const LEGACY_COLUMNS_AND_INDEXES: &[&str] = &[
        "ALTER TABLE mam_messages ADD COLUMN origin_dedup_sender_scope TEXT",
        "ALTER TABLE mam_messages ADD COLUMN origin_dedup_fingerprint TEXT",
        "CREATE UNIQUE INDEX idx_mam_origin_groupchat_sender_content_unique ON mam_messages(room_jid, origin_id, origin_dedup_sender_scope, origin_dedup_fingerprint) WHERE origin_id IS NOT NULL AND message_type = 'groupchat'",
        "CREATE UNIQUE INDEX idx_mam_origin_direct_content_unique ON mam_messages(room_jid, origin_id, origin_dedup_fingerprint) WHERE origin_id IS NOT NULL AND message_type <> 'groupchat'",
    ];

    #[tokio::test]
    async fn sqlite_schema_cutover_drops_origin_dedupe_and_preserves_origin_lookup() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("SQLite pool");
        ensure_sqlite_schema(&pool).await.expect("initial schema");
        for statement in LEGACY_COLUMNS_AND_INDEXES {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("legacy schema");
        }
        ensure_sqlite_schema(&pool).await.expect("cutover");
        ensure_sqlite_schema(&pool)
            .await
            .expect("idempotent cutover");
        let columns = sqlx::query("PRAGMA table_info(mam_messages)")
            .fetch_all(&pool)
            .await
            .expect("columns");
        let names: Vec<String> = columns.iter().map(|row| row.get("name")).collect();
        assert!(names.contains(&"origin_id".to_owned()));
        assert!(!names.iter().any(|name| name.starts_with("origin_dedup_")));
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'mam_messages'",
        )
        .fetch_all(&pool)
        .await
        .expect("indexes");
        assert!(indexes.contains(&"idx_mam_room_origin".to_owned()));
        assert!(!indexes.iter().any(|name| name.ends_with("content_unique")));
    }
}

#[cfg(test)]
#[path = "schema_ordinal_tests.rs"]
mod ordinal_tests;
