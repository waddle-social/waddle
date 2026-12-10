//! The bounded row count the join stores run inside their write transaction.

use waddle_db::{DatabaseError, Value, WriteTransaction};

/// The rows of `table` matching `clause`, counted through no more than
/// `bound` rows: a count at the bound means "at least the bound".
pub(super) fn count_bounded(
    transaction: &mut WriteTransaction<'_, '_>,
    table: &str,
    clause: &str,
    mut params: Vec<Value>,
    bound: usize,
) -> Result<usize, DatabaseError> {
    let sql = [
        "SELECT COUNT(*) FROM (SELECT 1 FROM ",
        table,
        clause,
        " LIMIT ?) AS bounded",
    ]
    .concat();
    params.push(bound.into());
    let count: i64 = match transaction.query(&sql, params)?.next_row() {
        Some(row) => row.get(0)?,
        None => 0,
    };
    Ok(usize::try_from(count).unwrap_or(usize::MAX))
}
