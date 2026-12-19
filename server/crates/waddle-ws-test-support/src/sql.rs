//! Observe and seed the running server's database from a test.
//!
//! The server keeps each tenant's database in one Turso file held open by
//! an owner thread, so a test cannot open it with sqlx. These helpers go
//! through the server's test-only `POST /api/test/sql` route instead (see
//! `waddle-server`'s `test_sql_route`), which runs the statement on the
//! default tenant's database through the same facade the server uses. They
//! work while the server runs.
//!
//! ```ignore
//! // Typed params: anything `Into<SqlValue>` (i64, i32, u32, f64, &str,
//! // String, Vec<u8>, Option<T>); `sql_params![..]` builds the slice.
//! let rows = server
//!     .sql_query(
//!         "SELECT version FROM roster_versions WHERE user_jid = ?",
//!         &sql_params!["alice@localhost"],
//!     )
//!     .await;
//! let version: i64 = rows[0].get_i64(0);
//!
//! let changed = server
//!     .sql_execute(
//!         "INSERT INTO roster_items (user_jid, contact_jid) VALUES (?, ?)",
//!         &sql_params!["alice@localhost", "chat@localhost"],
//!     )
//!     .await;
//! ```
//!
//! Every helper panics on a transport or SQL error, with the server's
//! message. Placeholders are positional `?`.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::TestServer;

/// A typed SQL value, as bound to a parameter or read from a column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SqlValue {
    Null(()),
    Int(i64),
    Real(f64),
    Text(String),
    /// Base64 (standard alphabet) bytes on the wire.
    Blob(String),
}

impl SqlValue {
    pub const NULL: SqlValue = SqlValue::Null(());

    pub fn blob(bytes: &[u8]) -> Self {
        SqlValue::Blob(BASE64_STANDARD.encode(bytes))
    }
}

impl From<i64> for SqlValue {
    fn from(v: i64) -> Self {
        SqlValue::Int(v)
    }
}
impl From<i32> for SqlValue {
    fn from(v: i32) -> Self {
        SqlValue::Int(i64::from(v))
    }
}
impl From<u32> for SqlValue {
    fn from(v: u32) -> Self {
        SqlValue::Int(i64::from(v))
    }
}
impl From<f64> for SqlValue {
    fn from(v: f64) -> Self {
        SqlValue::Real(v)
    }
}
impl From<&str> for SqlValue {
    fn from(v: &str) -> Self {
        SqlValue::Text(v.to_string())
    }
}
impl From<String> for SqlValue {
    fn from(v: String) -> Self {
        SqlValue::Text(v)
    }
}
impl From<Vec<u8>> for SqlValue {
    fn from(v: Vec<u8>) -> Self {
        SqlValue::blob(&v)
    }
}
impl<T: Into<SqlValue>> From<Option<T>> for SqlValue {
    fn from(v: Option<T>) -> Self {
        v.map_or(SqlValue::NULL, Into::into)
    }
}

/// Build a `[SqlValue]` parameter array: `&sql_params!["a", 1_i64]`.
#[macro_export]
macro_rules! sql_params {
    ($($value:expr),* $(,)?) => {
        [$($crate::sql::SqlValue::from($value)),*]
    };
}

/// One result row, with typed accessors by column index. Accessors panic
/// on a type mismatch or out-of-range index; `is_null` and the `_opt`
/// forms handle NULL.
#[derive(Debug, Clone, PartialEq)]
pub struct Row(Vec<SqlValue>);

impl Row {
    pub fn values(&self) -> &[SqlValue] {
        &self.0
    }

    fn value(&self, idx: usize) -> &SqlValue {
        self.0
            .get(idx)
            .unwrap_or_else(|| panic!("column {idx} out of range ({} columns)", self.0.len()))
    }

    pub fn is_null(&self, idx: usize) -> bool {
        matches!(self.value(idx), SqlValue::Null(()))
    }

    pub fn get_i64(&self, idx: usize) -> i64 {
        match self.value(idx) {
            SqlValue::Int(v) => *v,
            other => panic!("column {idx} is not an integer: {other:?}"),
        }
    }

    pub fn get_f64(&self, idx: usize) -> f64 {
        match self.value(idx) {
            SqlValue::Real(v) => *v,
            SqlValue::Int(v) => *v as f64,
            other => panic!("column {idx} is not a real: {other:?}"),
        }
    }

    pub fn get_str(&self, idx: usize) -> &str {
        match self.value(idx) {
            SqlValue::Text(v) => v,
            other => panic!("column {idx} is not text: {other:?}"),
        }
    }

    pub fn get_blob(&self, idx: usize) -> Vec<u8> {
        match self.value(idx) {
            SqlValue::Blob(v) => BASE64_STANDARD
                .decode(v)
                .unwrap_or_else(|e| panic!("column {idx} blob is not base64: {e}")),
            other => panic!("column {idx} is not a blob: {other:?}"),
        }
    }

    pub fn get_i64_opt(&self, idx: usize) -> Option<i64> {
        (!self.is_null(idx)).then(|| self.get_i64(idx))
    }

    pub fn get_str_opt(&self, idx: usize) -> Option<&str> {
        (!self.is_null(idx)).then(|| self.get_str(idx))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SqlRequest<'a> {
    mode: &'a str,
    sql: &'a str,
    params: &'a [SqlValue],
    #[serde(skip_serializing_if = "Option::is_none")]
    tenant: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlResponse {
    rows: Option<Vec<Vec<SqlValue>>>,
    rows_affected: Option<u64>,
}

/// The hostname of the default tenant's manifest, in a suite that writes
/// manifests: such a server answers only requests for a tenant's hostname.
/// A server without manifests answers for any.
const DEFAULT_TENANT_HOST: &str = "localhost";

fn rows_of(response: SqlResponse) -> Vec<Row> {
    response
        .rows
        .unwrap_or_default()
        .into_iter()
        .map(Row)
        .collect()
}

impl TestServer {
    /// Run `sql` on `tenant`'s database, or the default tenant's.
    async fn sql_call(
        &self,
        tenant: Option<&str>,
        mode: &str,
        sql: &str,
        params: &[SqlValue],
    ) -> SqlResponse {
        let response = reqwest::Client::new()
            .post(format!("{}/api/test/sql", self.http_base_url()))
            .header(reqwest::header::HOST, DEFAULT_TENANT_HOST)
            .header("X-Waddle-Test-Token", &self.test_sql_token)
            .json(&SqlRequest {
                mode,
                sql,
                params,
                tenant,
            })
            .send()
            .await
            .unwrap_or_else(|e| panic!("test sql request failed: {e}"));
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            panic!("test sql `{sql}` failed with {status}: {body}");
        }
        response
            .json()
            .await
            .unwrap_or_else(|e| panic!("test sql response was not JSON: {e}"))
    }

    /// Run a read statement on the default tenant's database and return
    /// its rows.
    pub async fn sql_query(&self, sql: &str, params: &[SqlValue]) -> Vec<Row> {
        rows_of(self.sql_call(None, "query", sql, params).await)
    }

    /// [`Self::sql_query`] on the database of another tenant of the server,
    /// by its id.
    pub async fn sql_query_in(&self, tenant: &str, sql: &str, params: &[SqlValue]) -> Vec<Row> {
        rows_of(self.sql_call(Some(tenant), "query", sql, params).await)
    }

    /// Run a write statement on the default tenant's database, committed
    /// before it returns; yields the rows affected.
    pub async fn sql_execute(&self, sql: &str, params: &[SqlValue]) -> u64 {
        self.sql_call(None, "execute", sql, params)
            .await
            .rows_affected
            .unwrap_or_default()
    }

    /// Run the production unanswered-call scan on the server's outboxes as
    /// if the clock read `now_ms` (Unix milliseconds), reading at most
    /// `batch_size` calls per page. The scan's memory of settled calls is
    /// kept by the server across calls. Returns whether the scan succeeded.
    pub async fn sweep_unanswered_calls(&self, now_ms: i64, batch_size: usize) -> bool {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Request {
            now_ms: i64,
            batch_size: usize,
        }
        #[derive(Deserialize)]
        struct Response {
            succeeded: bool,
        }
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/test/sweep-unanswered-calls",
                self.http_base_url()
            ))
            .header("X-Waddle-Test-Token", &self.test_sql_token)
            .json(&Request { now_ms, batch_size })
            .send()
            .await
            .unwrap_or_else(|e| panic!("unanswered-call sweep request failed: {e}"));
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            panic!("unanswered-call sweep failed with {status}: {body}");
        }
        response
            .json::<Response>()
            .await
            .unwrap_or_else(|e| panic!("unanswered-call sweep response was not JSON: {e}"))
            .succeeded
    }

    /// Run one pass of the production meeting room sweep as if the clock
    /// read `now_ms` (Unix milliseconds). The sweep's memory of events it
    /// found missing is kept by the server across calls.
    pub async fn sweep_meeting_rooms(&self, now_ms: i64) -> MeetingSweepReport {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Request {
            now_ms: i64,
        }
        let response = reqwest::Client::new()
            .post(format!(
                "{}/api/test/sweep-meeting-rooms",
                self.http_base_url()
            ))
            .header(reqwest::header::HOST, DEFAULT_TENANT_HOST)
            .header("X-Waddle-Test-Token", &self.test_sql_token)
            .json(&Request { now_ms })
            .send()
            .await
            .unwrap_or_else(|e| panic!("meeting room sweep request failed: {e}"));
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            panic!("meeting room sweep failed with {status}: {body}");
        }
        response
            .json()
            .await
            .unwrap_or_else(|e| panic!("meeting room sweep response was not JSON: {e}"))
    }
}

/// What one pass of the meeting room sweep did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingSweepReport {
    /// Rooms archived.
    pub archived: usize,
    /// Rooms whose missing event was treated as cancelled.
    pub cancelled: usize,
    /// Marked events given a room.
    pub provisioned: usize,
}
