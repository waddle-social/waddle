pub(super) fn migrations_table_sql() -> &'static str {
    r#"
    CREATE TABLE IF NOT EXISTS _migrations (
        version INTEGER PRIMARY KEY,
        description TEXT NOT NULL,
        checksum TEXT,
        applied_at TEXT NOT NULL DEFAULT (datetime('now'))
    )
    "#
}
