//! Reading the control database, read-only and from one snapshot.

use std::path::Path;

use sqlx::sqlite::{SqliteConnectOptions, SqliteRow};
use sqlx::{ConnectOptions, Row, SqliteConnection};
use waddle_tenancy::tenant_db::Value;

use super::error::MigrateError;

/// An open control database. Its connection holds one read transaction for
/// the whole run, so every table is read as of the same moment.
pub struct Source {
    conn: SqliteConnection,
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

impl Source {
    pub async fn open(path: &Path) -> Result<Self, MigrateError> {
        if !path.is_file() {
            return Err(MigrateError::Usage(format!(
                "{} is not a database file",
                path.display()
            )));
        }
        let mut conn = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .create_if_missing(false)
            .connect()
            .await?;
        sqlx::query("BEGIN").execute(&mut conn).await?;
        Ok(Self { conn })
    }

    /// The user tables of the database.
    pub async fn tables(&mut self) -> Result<Vec<String>, MigrateError> {
        let rows = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .fetch_all(&mut self.conn)
        .await?;
        Ok(rows.iter().map(|row| row.get::<String, _>(0)).collect())
    }

    pub async fn columns(&mut self, table: &str) -> Result<Vec<String>, MigrateError> {
        let rows = sqlx::query(&format!("PRAGMA table_info({})", quote(table)))
            .fetch_all(&mut self.conn)
            .await?;
        Ok(rows
            .iter()
            .map(|row| row.get::<String, _>("name"))
            .collect())
    }

    pub async fn count(&mut self, table: &str) -> Result<u64, MigrateError> {
        let row = sqlx::query(&format!("SELECT COUNT(*) FROM {}", quote(table)))
            .fetch_one(&mut self.conn)
            .await?;
        Ok(u64::try_from(row.get::<i64, _>(0)).unwrap_or(0))
    }

    /// How many rows of `table` have `column` greater than `bound`.
    pub async fn count_greater(
        &mut self,
        table: &str,
        column: &str,
        bound: i64,
    ) -> Result<u64, MigrateError> {
        let row = sqlx::query(&format!(
            "SELECT COUNT(*) FROM {} WHERE {} > ?",
            quote(table),
            quote(column)
        ))
        .bind(bound)
        .fetch_one(&mut self.conn)
        .await?;
        Ok(u64::try_from(row.get::<i64, _>(0)).unwrap_or(0))
    }

    /// The statement that reads `columns` of `table`, each preceded by its
    /// `typeof`, for [`decode`].
    pub fn scan_sql(table: &str, columns: &[String], order_by: Option<&str>) -> String {
        let projection = columns
            .iter()
            .map(|column| format!("typeof({0}), {0}", quote(column)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!("SELECT {projection} FROM {}", quote(table));
        if let Some(order_by) = order_by {
            sql.push_str(" ORDER BY ");
            sql.push_str(order_by);
        }
        sql
    }

    pub fn connection(&mut self) -> &mut SqliteConnection {
        &mut self.conn
    }
}

/// Decode a row projected as `typeof(c), c` pairs by the value's own type,
/// whatever the column was declared as.
pub fn decode(row: &SqliteRow, columns: usize) -> Result<Vec<Value>, MigrateError> {
    let mut values = Vec::with_capacity(columns);
    for index in 0..columns {
        let kind: String = row.try_get(index * 2)?;
        let at = index * 2 + 1;
        values.push(match kind.as_str() {
            "null" => Value::Null,
            "integer" => Value::Integer(row.try_get_unchecked::<i64, _>(at)?),
            "real" => Value::Real(row.try_get_unchecked::<f64, _>(at)?),
            "text" => Value::Text(row.try_get_unchecked::<String, _>(at)?),
            "blob" => Value::Blob(row.try_get_unchecked::<Vec<u8>, _>(at)?),
            other => {
                return Err(MigrateError::Internal(format!(
                    "unexpected SQLite type {other}"
                )))
            }
        });
    }
    Ok(values)
}
