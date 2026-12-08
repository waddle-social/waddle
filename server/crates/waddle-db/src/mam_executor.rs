//! [`MamSqlExecutor`] over the database facade, so MAM storage runs on every
//! backend, including the per-tenant one (ADR-0022).

use async_trait::async_trait;
use waddle_xmpp::mam::{MamRow, MamSqlError, MamSqlExecutor, MamSqlSyncExecutor, MamValue};

use super::{ConnectionGuard, DatabaseError, Row, Rows, Transaction, Value, WriteTransaction};

fn to_value(value: MamValue) -> Value {
    match value {
        MamValue::Null => Value::NullText,
        MamValue::Integer(v) => Value::Integer(v),
        MamValue::Real(v) => Value::Real(v),
        MamValue::Text(v) => Value::Text(v),
        MamValue::Blob(v) => Value::Blob(v),
    }
}

fn to_params(params: Vec<MamValue>) -> Vec<Value> {
    params.into_iter().map(to_value).collect()
}

fn to_row(row: &Row, columns: usize) -> Result<MamRow, MamSqlError> {
    let mut values = Vec::with_capacity(columns);
    for idx in 0..columns {
        values.push(match row.value(idx).map_err(to_error)? {
            Value::NullInteger | Value::NullReal | Value::NullText | Value::NullBlob => {
                MamValue::Null
            }
            Value::Integer(v) => MamValue::Integer(v),
            Value::Real(v) => MamValue::Real(v),
            Value::Text(v) => MamValue::Text(v),
            Value::Blob(v) => MamValue::Blob(v),
        });
    }
    Ok(MamRow::new(values))
}

fn collect(mut rows: Rows) -> Result<Vec<MamRow>, MamSqlError> {
    let columns = rows.column_count();
    let mut out = Vec::new();
    while let Some(row) = rows.next_row() {
        out.push(to_row(&row, columns)?);
    }
    Ok(out)
}

fn is_unique_violation(error: &DatabaseError) -> bool {
    match error {
        DatabaseError::Tenant(waddle_tenancy::TenantDbError::Constraint(message)) => {
            message.contains("UNIQUE")
        }
        _ => false,
    }
}

fn to_error(error: DatabaseError) -> MamSqlError {
    let unique = is_unique_violation(&error);
    MamSqlError::new(error, unique)
}

#[async_trait]
impl MamSqlExecutor for Transaction<'_> {
    fn in_transaction(&self) -> bool {
        true
    }

    async fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError> {
        Transaction::execute(self, sql, to_params(params))
            .await
            .map_err(to_error)
    }

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: Vec<MamValue>,
    ) -> Result<Vec<MamRow>, MamSqlError> {
        collect(
            Transaction::query(self, sql, to_params(params))
                .await
                .map_err(to_error)?,
        )
    }
}

/// A guard runs each statement on its own; it is not a transaction, so
/// transactional MAM writes are refused on it and only reads are served.
#[async_trait]
impl MamSqlExecutor for ConnectionGuard {
    fn in_transaction(&self) -> bool {
        false
    }

    async fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError> {
        ConnectionGuard::execute(self, sql, to_params(params))
            .await
            .map_err(to_error)
    }

    async fn fetch_all(
        &mut self,
        sql: &str,
        params: Vec<MamValue>,
    ) -> Result<Vec<MamRow>, MamSqlError> {
        collect(
            ConnectionGuard::query(self, sql, to_params(params))
                .await
                .map_err(to_error)?,
        )
    }
}

/// A synchronous write closure's transaction runs MAM statements on the
/// writer thread without an await.
impl MamSqlSyncExecutor for WriteTransaction<'_, '_> {
    fn in_transaction(&self) -> bool {
        true
    }

    fn execute(&mut self, sql: &str, params: Vec<MamValue>) -> Result<u64, MamSqlError> {
        WriteTransaction::execute(self, sql, to_params(params)).map_err(to_error)
    }

    fn fetch_all(&mut self, sql: &str, params: Vec<MamValue>) -> Result<Vec<MamRow>, MamSqlError> {
        collect(WriteTransaction::query(self, sql, to_params(params)).map_err(to_error)?)
    }
}
