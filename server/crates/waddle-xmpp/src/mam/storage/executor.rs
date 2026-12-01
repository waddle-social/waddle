//! Minimal SQL executor seam for MAM storage (SQLite dialect).
//!
//! MAM statements run through [`MamSqlExecutor`] over a neutral
//! [`MamValue`]/[`MamRow`] so the same code serves an sqlx SQLite connection
//! and the server's database transaction, including the per-tenant backend
//! (ADR-0022). Placeholders are positional `?`.

use async_trait::async_trait;
use sqlx::{Row as _, SqliteConnection};

/// A bindable or decoded SQL value.
#[derive(Debug, Clone, PartialEq)]
pub enum MamValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<&str> for MamValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for MamValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&String> for MamValue {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl From<i64> for MamValue {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl<T: Into<MamValue>> From<Option<T>> for MamValue {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

/// Error from a [`MamSqlExecutor`]. The originating driver error is retained
/// so callers can classify it (retry class, timeouts) by downcasting.
#[derive(Debug)]
pub struct MamSqlError {
    source: Box<dyn std::error::Error + Send + Sync + 'static>,
    unique_violation: bool,
}

impl MamSqlError {
    pub fn new(
        source: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
        unique_violation: bool,
    ) -> Self {
        Self {
            source: source.into(),
            unique_violation,
        }
    }

    /// A decode or usage error that is not a database failure.
    pub fn message(message: impl Into<String>) -> Self {
        Self::new(message.into(), false)
    }

    pub fn is_unique_violation(&self) -> bool {
        self.unique_violation
    }

    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        self.source.downcast_ref::<T>()
    }
}

impl std::fmt::Display for MamSqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for MamSqlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl From<sqlx::Error> for MamSqlError {
    fn from(error: sqlx::Error) -> Self {
        let unique = error
            .as_database_error()
            .is_some_and(|error| error.is_unique_violation());
        Self::new(error, unique)
    }
}

/// One materialized result row.
#[derive(Debug, Clone, PartialEq)]
pub struct MamRow(Vec<MamValue>);

impl MamRow {
    pub fn new(values: Vec<MamValue>) -> Self {
        Self(values)
    }

    fn value(&self, idx: usize) -> Result<&MamValue, MamSqlError> {
        self.0
            .get(idx)
            .ok_or_else(|| MamSqlError::message(format!("column index {idx} out of bounds")))
    }

    pub fn get_opt_text(&self, idx: usize) -> Result<Option<String>, MamSqlError> {
        match self.value(idx)? {
            MamValue::Null => Ok(None),
            MamValue::Text(value) => Ok(Some(value.clone())),
            MamValue::Integer(value) => Ok(Some(value.to_string())),
            MamValue::Real(value) => Ok(Some(value.to_string())),
            MamValue::Blob(value) => String::from_utf8(value.clone())
                .map(Some)
                .map_err(|error| MamSqlError::message(format!("invalid utf8 text: {error}"))),
        }
    }

    pub fn get_text(&self, idx: usize) -> Result<String, MamSqlError> {
        self.get_opt_text(idx)?
            .ok_or_else(|| MamSqlError::message(format!("unexpected NULL in column {idx}")))
    }

    pub fn get_opt_i64(&self, idx: usize) -> Result<Option<i64>, MamSqlError> {
        match self.value(idx)? {
            MamValue::Null => Ok(None),
            MamValue::Integer(value) => Ok(Some(*value)),
            other => Err(MamSqlError::message(format!(
                "column {idx} is not an integer: {other:?}"
            ))),
        }
    }

    pub fn get_i64(&self, idx: usize) -> Result<i64, MamSqlError> {
        self.get_opt_i64(idx)?
            .ok_or_else(|| MamSqlError::message(format!("unexpected NULL in column {idx}")))
    }
}

/// Runs MAM SQL on one connection or transaction.
#[async_trait]
pub trait MamSqlExecutor: Send {
    /// Whether statements run inside a caller-owned transaction.
    fn in_transaction(&self) -> bool;

    async fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError>;

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: Vec<MamValue>,
    ) -> Result<Vec<MamRow>, MamSqlError>;

    async fn fetch_optional(
        &mut self,
        sql: &str,
        params: Vec<MamValue>,
    ) -> Result<Option<MamRow>, MamSqlError> {
        Ok(self.fetch_all(sql, params).await?.into_iter().next())
    }
}

/// Incrementally built statement with positional `?` binds.
#[derive(Debug, Default)]
pub struct MamSql {
    sql: String,
    params: Vec<MamValue>,
}

impl MamSql {
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    pub fn push(&mut self, sql: &str) -> &mut Self {
        self.sql.push_str(sql);
        self
    }

    pub fn push_bind(&mut self, value: impl Into<MamValue>) -> &mut Self {
        self.sql.push('?');
        self.params.push(value.into());
        self
    }

    /// Push `?, ?, ...`, one bind per value.
    pub fn push_bind_list<V: Into<MamValue>>(
        &mut self,
        values: impl IntoIterator<Item = V>,
    ) -> &mut Self {
        for (index, value) in values.into_iter().enumerate() {
            if index > 0 {
                self.sql.push_str(", ");
            }
            self.push_bind(value);
        }
        self
    }

    pub async fn execute(self, conn: &mut dyn MamSqlExecutor) -> Result<u64, MamSqlError> {
        conn.execute(&self.sql, self.params).await
    }

    pub async fn fetch_all(
        self,
        conn: &mut dyn MamSqlExecutor,
    ) -> Result<Vec<MamRow>, MamSqlError> {
        conn.fetch_all(&self.sql, self.params).await
    }

    pub async fn fetch_optional(
        self,
        conn: &mut dyn MamSqlExecutor,
    ) -> Result<Option<MamRow>, MamSqlError> {
        conn.fetch_optional(&self.sql, self.params).await
    }
}

fn sqlite_row(row: &sqlx::sqlite::SqliteRow) -> MamRow {
    MamRow::new(
        (0..row.len())
            .map(|idx| {
                if let Ok(value) = row.try_get::<Option<i64>, _>(idx) {
                    return value.map_or(MamValue::Null, MamValue::Integer);
                }
                if let Ok(value) = row.try_get::<Option<f64>, _>(idx) {
                    return value.map_or(MamValue::Null, MamValue::Real);
                }
                if let Ok(value) = row.try_get::<Option<String>, _>(idx) {
                    return value.map_or(MamValue::Null, MamValue::Text);
                }
                if let Ok(value) = row.try_get::<Option<Vec<u8>>, _>(idx) {
                    return value.map_or(MamValue::Null, MamValue::Blob);
                }
                MamValue::Null
            })
            .collect(),
    )
}

fn bind_all(
    sql: &str,
    params: Vec<MamValue>,
) -> sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'_>> {
    let mut query = sqlx::query(sql);
    for value in params {
        query = match value {
            MamValue::Null => query.bind(Option::<String>::None),
            MamValue::Integer(value) => query.bind(value),
            MamValue::Real(value) => query.bind(value),
            MamValue::Text(value) => query.bind(value),
            MamValue::Blob(value) => query.bind(value),
        };
    }
    query
}

#[async_trait]
impl MamSqlExecutor for SqliteConnection {
    fn in_transaction(&self) -> bool {
        use sqlx::Connection as _;
        self.is_in_transaction()
    }

    async fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError> {
        Ok(bind_all(sql, params)
            .execute(&mut *self)
            .await?
            .rows_affected())
    }

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: Vec<MamValue>,
    ) -> Result<Vec<MamRow>, MamSqlError> {
        let rows = bind_all(sql, params).fetch_all(&mut *self).await?;
        Ok(rows.iter().map(sqlite_row).collect())
    }
}
