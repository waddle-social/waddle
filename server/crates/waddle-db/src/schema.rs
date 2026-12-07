pub fn i64_sql_type() -> &'static str {
    "INTEGER"
}

/// Null-safe equality operator. SQLite's `IS` has been
/// null-safe forever, while the standard `IS NOT DISTINCT FROM`
/// spelling only landed in SQLite 3.39 — and the build links the host
/// SQLite, so its availability is environment-dependent (#1612 review
/// round 11).
pub fn null_safe_eq() -> &'static str {
    "IS"
}
