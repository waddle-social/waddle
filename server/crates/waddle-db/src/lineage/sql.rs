pub(crate) const LINEAGE_FORMAT: i64 = 1;

pub(super) const LINEAGE_COLUMNS: [&str; 5] = [
    "id",
    "format",
    "lineage_uuid",
    "deployment_uuid",
    "stamped_at",
];

/// The singleton-shape probe both the async and the synchronous attestation run first.
pub(super) const SINGLE_ROW_SQL: &str =
    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN id = 1 THEN 0 ELSE 1 END), 0) FROM _lineage";

pub(super) fn lineage_table_sql() -> &'static str {
    r#"
    CREATE TABLE IF NOT EXISTS _lineage (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        format INTEGER NOT NULL,
        lineage_uuid TEXT NOT NULL,
        deployment_uuid TEXT NOT NULL,
        stamped_at TEXT NOT NULL DEFAULT (datetime('now'))
    )
    "#
}

pub(super) fn read_row_sql(table: &str) -> String {
    format!("SELECT format, lineage_uuid, deployment_uuid FROM {table} WHERE id = 1")
}
