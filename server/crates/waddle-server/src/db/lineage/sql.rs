pub(crate) const LINEAGE_FORMAT: i64 = 1;

pub(super) const LINEAGE_COLUMNS: [&str; 5] = [
    "id",
    "format",
    "lineage_uuid",
    "deployment_uuid",
    "stamped_at",
];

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
