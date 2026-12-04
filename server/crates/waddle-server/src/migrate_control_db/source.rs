//! Reading the control database, read-only and from one snapshot.

use std::path::Path;

use turso::Builder;
use waddle_tenancy::tenant_db::Value;

use super::error::MigrateError;

/// An open control database. Its connection holds one read transaction for
/// the whole run, so every table is read as of the same moment.
pub struct Source {
    _db: turso::Database,
    conn: turso::Connection,
}

/// The rows of one scan, decoded by each value's own type.
pub struct Scan {
    rows: turso::Rows,
    columns: usize,
}

impl Scan {
    pub async fn next(&mut self) -> Result<Option<Vec<Value>>, MigrateError> {
        let Some(row) = self.rows.next().await? else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(self.columns);
        for index in 0..self.columns {
            values.push(match row.get_value(index)? {
                turso::Value::Null => Value::Null,
                turso::Value::Integer(value) => Value::Integer(value),
                turso::Value::Real(value) => Value::Real(value),
                turso::Value::Text(value) => Value::Text(value),
                turso::Value::Blob(value) => Value::Blob(value),
            });
        }
        Ok(Some(values))
    }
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
        let location = path
            .to_str()
            .ok_or_else(|| MigrateError::Usage(format!("{} is not valid UTF-8", path.display())))?;
        let db = Builder::new_local(location).build().await?;
        let conn = db.connect()?;
        conn.execute("BEGIN", ()).await?;
        Ok(Self { _db: db, conn })
    }

    async fn strings(&mut self, sql: &str, column: usize) -> Result<Vec<String>, MigrateError> {
        let mut rows = self.conn.query(sql, ()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            if let turso::Value::Text(value) = row.get_value(column)? {
                out.push(value);
            }
        }
        Ok(out)
    }

    async fn number(&mut self, sql: &str) -> Result<u64, MigrateError> {
        let mut rows = self.conn.query(sql, ()).await?;
        let count = match rows.next().await? {
            Some(row) => match row.get_value(0)? {
                turso::Value::Integer(value) => value,
                _ => 0,
            },
            None => 0,
        };
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// The user tables of the database.
    pub async fn tables(&mut self) -> Result<Vec<String>, MigrateError> {
        self.strings(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND substr(name, 1, 8) <> '__turso_' \
             ORDER BY name",
            0,
        )
        .await
    }

    pub async fn columns(&mut self, table: &str) -> Result<Vec<String>, MigrateError> {
        self.strings(&format!("PRAGMA table_info({})", quote(table)), 1)
            .await
    }

    pub async fn count(&mut self, table: &str) -> Result<u64, MigrateError> {
        self.number(&format!("SELECT COUNT(*) FROM {}", quote(table)))
            .await
    }

    /// How many rows of `table` have `column` greater than `bound`.
    pub async fn count_greater(
        &mut self,
        table: &str,
        column: &str,
        bound: i64,
    ) -> Result<u64, MigrateError> {
        self.number(&format!(
            "SELECT COUNT(*) FROM {} WHERE {} > {bound}",
            quote(table),
            quote(column)
        ))
        .await
    }

    /// Read `columns` of `table`, in `order_by` order when given.
    pub async fn scan(
        &mut self,
        table: &str,
        columns: &[String],
        order_by: Option<&str>,
    ) -> Result<Scan, MigrateError> {
        let projection = columns
            .iter()
            .map(|column| quote(column))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!("SELECT {projection} FROM {}", quote(table));
        if let Some(order_by) = order_by {
            sql.push_str(" ORDER BY ");
            sql.push_str(order_by);
        }
        let rows = self.conn.query(&sql, ()).await?;
        Ok(Scan {
            rows,
            columns: columns.len(),
        })
    }
}
