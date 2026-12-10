use std::future::Future;
use std::marker::PhantomData;

use waddle_tenancy::tenant_db::{TenantTxHandle, TxMode, TxSite};
use waddle_tenancy::{TenantDb, TenantTx};

use super::{DatabaseError, IntoParams, Row, Rows, Value};

fn tenant_params(params: Vec<Value>) -> Vec<waddle_tenancy::tenant_db::Value> {
    use waddle_tenancy::tenant_db::Value as T;
    params
        .into_iter()
        .map(|value| match value {
            Value::NullInteger | Value::NullReal | Value::NullText | Value::NullBlob => T::Null,
            Value::Integer(v) => T::Integer(v),
            Value::Real(v) => T::Real(v),
            Value::Text(v) => T::Text(v),
            Value::Blob(v) => T::Blob(v),
        })
        .collect()
}

fn tenant_rows_to_rows(rows: Vec<waddle_tenancy::tenant_db::Row>) -> Rows {
    use waddle_tenancy::tenant_db::Value as T;
    let column_count = rows.first().map(|row| row.len()).unwrap_or(0);
    let converted = rows
        .into_iter()
        .map(|row| Row {
            values: row
                .into_values()
                .into_iter()
                .map(|value| match value {
                    // An untyped NULL decodes as the first nullable type it is
                    // probed with (integer).
                    T::Null => Value::NullInteger,
                    T::Integer(v) => Value::Integer(v),
                    T::Real(v) => Value::Real(v),
                    T::Text(v) => Value::Text(v),
                    T::Blob(v) => Value::Blob(v),
                })
                .collect(),
        })
        .collect();
    Rows {
        rows: converted,
        cursor: 0,
        column_count,
    }
}

/// The synchronous transaction a [`Database::write`](super::Database::write)
/// closure runs in. Statements execute on the tenant's owner thread between
/// `BEGIN IMMEDIATE` and `COMMIT`, so they must not block on anything else.
pub struct WriteTransaction<'a, 'b> {
    tx: &'a mut TenantTx<'b>,
}

impl<'a, 'b> WriteTransaction<'a, 'b> {
    pub(super) fn new(tx: &'a mut TenantTx<'b>) -> Self {
        Self { tx }
    }

    /// Execute a statement that returns no rows; returns the rows changed.
    pub fn execute(&mut self, sql: &str, params: impl IntoParams) -> Result<u64, DatabaseError> {
        Ok(self.tx.execute(sql, tenant_params(params.into_params()))?)
    }

    /// Run a row-returning statement (`SELECT`, `... RETURNING`).
    pub fn query(&mut self, sql: &str, params: impl IntoParams) -> Result<Rows, DatabaseError> {
        Ok(tenant_rows_to_rows(
            self.tx.query(sql, tenant_params(params.into_params()))?,
        ))
    }

    /// The first row of a row-returning statement, if any.
    pub fn query_one(
        &mut self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<Option<Row>, DatabaseError> {
        Ok(self.query(sql, params)?.next_row())
    }

    /// Run several `;`-separated statements without parameters.
    pub fn execute_batch(&mut self, sql: &str) -> Result<(), DatabaseError> {
        Ok(self.tx.execute_batch(sql)?)
    }
}

/// Connection guard: each statement runs on its own against the tenant
/// database, outside any transaction.
#[derive(Clone)]
pub struct ConnectionGuard {
    db: TenantDb,
}

impl ConnectionGuard {
    pub(super) fn new(db: TenantDb) -> Self {
        Self { db }
    }

    /// Not an `async fn`: the returned future carries the caller's source
    /// location (`#[track_caller]`) as the call-site label of the job's
    /// wait and run time.
    #[track_caller]
    pub fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> impl Future<Output = Result<u64, DatabaseError>> + '_ {
        let site = TxSite::caller();
        let (sql, params) = (sql.to_owned(), tenant_params(params.into_params()));
        async move { Ok(self.db.execute_at(site, sql, params).await?) }
    }

    #[track_caller]
    pub fn execute_batch(&self, sql: &str) -> impl Future<Output = Result<(), DatabaseError>> + '_ {
        let site = TxSite::caller();
        let sql = sql.to_owned();
        async move {
            // One write transaction on the owner thread, held for the batch only.
            self.db
                .transaction_at(site, move |tx| tx.execute_batch(&sql))
                .await?;
            Ok(())
        }
    }

    #[track_caller]
    pub fn query(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> impl Future<Output = Result<Rows, DatabaseError>> + '_ {
        let site = TxSite::caller();
        let (sql, params) = (sql.to_owned(), tenant_params(params.into_params()));
        async move {
            Ok(tenant_rows_to_rows(
                self.db.query_at(site, sql, params).await?,
            ))
        }
    }
}

/// A database transaction obtained from [`Database::begin`](super::Database::begin).
///
/// Statements run on the tenant's owner or read thread in order, so multiple
/// `execute` calls observe each other's writes atomically. Drop without
/// calling [`Transaction::commit`] to roll back.
pub struct Transaction<'a> {
    tx: TenantTxHandle,
    _database: PhantomData<&'a ()>,
}

impl<'a> Transaction<'a> {
    /// Begin a tenant transaction in `mode`.
    pub(super) async fn begin(
        db: &'a TenantDb,
        mode: TxMode,
        site: TxSite,
    ) -> Result<Self, DatabaseError> {
        Ok(Self {
            tx: db.begin_at(mode, site).await?,
            _database: PhantomData,
        })
    }

    /// Execute a write statement inside the transaction.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, DatabaseError> {
        Ok(self
            .tx
            .execute(sql, tenant_params(params.into_params()))
            .await?)
    }

    /// Query rows inside the transaction.
    pub async fn query(
        &mut self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<Rows, DatabaseError> {
        Ok(tenant_rows_to_rows(
            self.tx
                .query(sql, tenant_params(params.into_params()))
                .await?,
        ))
    }

    /// Execute a batch of SQL statements inside the transaction, so the whole
    /// batch participates in the caller's commit/rollback boundary.
    pub async fn execute_batch(&mut self, sql: &str) -> Result<(), DatabaseError> {
        self.tx.execute_batch(sql).await?;
        Ok(())
    }

    /// Complete rollback before a caller reads state using another connection.
    pub async fn rollback(self) -> Result<(), DatabaseError> {
        self.tx.rollback().await?;
        Ok(())
    }

    /// Commit the transaction. Drops without commit roll back automatically.
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    async fn read_transaction_batch_rows(db: &Database, table: &str) -> Vec<(i64, String)> {
        let conn = db.guard().await.expect("acquire read guard");
        let mut rows = conn
            .query(&format!("SELECT id, value FROM {table} ORDER BY id"), ())
            .await
            .expect("query execute_batch rows");
        let mut values = Vec::new();
        while let Some(row) = rows.next().await.expect("iterate execute_batch rows") {
            values.push((
                row.get::<i64>(0).expect("row id"),
                row.get::<String>(1).expect("row value"),
            ));
        }
        values
    }

    async fn assert_transaction_batch_table_absent(db: &Database, table: &str) {
        let conn = db.guard().await.expect("acquire read guard");
        let result = conn
            .query(&format!("SELECT id, value FROM {table}"), ())
            .await;
        assert!(
            result.is_err(),
            "uncommitted batch-created table {table} must not survive transaction drop"
        );
    }

    async fn read_transaction_batch_rows_in_tx(
        tx: &mut Transaction<'_>,
        table: &str,
    ) -> Vec<(i64, String)> {
        let mut rows = tx
            .query(&format!("SELECT id, value FROM {table} ORDER BY id"), ())
            .await
            .expect("query execute_batch rows in transaction");
        let mut values = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .expect("iterate execute_batch rows in transaction")
        {
            values.push((
                row.get::<i64>(0).expect("row id"),
                row.get::<String>(1).expect("row value"),
            ));
        }
        values
    }

    #[tokio::test]
    async fn transaction_execute_batch_commits_atomically() {
        let db = Database::in_memory("transaction-execute-batch-commit")
            .await
            .expect("open test database");
        let table = "tx_execute_batch_commit";
        let mut tx = db.begin_immediate().await.expect("begin commit tx");
        tx.execute_batch(&format!(
            "CREATE TABLE {table} (id BIGINT PRIMARY KEY, value TEXT NOT NULL UNIQUE);\
             INSERT INTO {table} (id, value) VALUES (1, 'alpha');\
             INSERT INTO {table} (id, value) VALUES (2, 'beta');"
        ))
        .await
        .expect("execute commit batch");
        assert_eq!(
            read_transaction_batch_rows_in_tx(&mut tx, table).await,
            vec![(1, "alpha".to_string()), (2, "beta".to_string())]
        );
        tx.commit().await.expect("commit execute_batch tx");

        assert_eq!(
            read_transaction_batch_rows(&db, table).await,
            vec![(1, "alpha".to_string()), (2, "beta".to_string())]
        );
    }

    #[tokio::test]
    async fn transaction_execute_batch_rolls_back_atomically() {
        let db = Database::in_memory("transaction-execute-batch-rollback")
            .await
            .expect("open test database");
        let table = "tx_execute_batch_rollback";
        {
            let mut tx = db.begin_immediate().await.expect("begin rollback tx");
            tx.execute_batch(&format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, value TEXT NOT NULL UNIQUE);\
                 INSERT INTO {table} (id, value) VALUES (1, 'alpha');"
            ))
            .await
            .expect("execute rollback batch");
            assert_eq!(
                read_transaction_batch_rows_in_tx(&mut tx, table).await,
                vec![(1, "alpha".to_string())]
            );
        }

        assert_transaction_batch_table_absent(&db, table).await;
    }
}
