//! Test-only HTTP route running SQL against the default tenant's live
//! database, so end-to-end suites can seed and observe server state while
//! the server runs. The tenant database is one Turso file held open by its
//! owner thread, so a test cannot open it directly; this route goes through
//! the same [`Database`] facade the server uses.
//!
//! Hardening matches `profile_publish_route`: mounted only when
//! `fixed_test_account_enabled` is true AND a non-empty
//! `WADDLE_TEST_SQL_TOKEN` env var is set; every request must carry
//! `X-Waddle-Test-Token` matching it (missing or wrong: 401).
//!
//! ```json
//! POST /api/test/sql
//! { "mode": "query" | "execute",
//!   "sql": "SELECT a FROM t WHERE b = ?",
//!   "params": [ {"null":null} | {"int":1} | {"real":1.5}
//!             | {"text":"x"} | {"blob":"<base64>"} ] }
//! ```
//!
//! `query` answers `{"rows": [[<typed value>, ...], ...]}`, each value in
//! the same shape as a param; `execute` answers `{"rowsAffected": n}`. A
//! failing statement answers 400 with the database error, and its
//! transaction is rolled back.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::db::{Database, Value};
use crate::server::routes::websocket::WebSocketState;

/// Header name carrying the per-process auth token.
const AUTH_HEADER: &str = "x-waddle-test-token";

#[derive(Debug, Clone)]
pub struct TestSqlAuth {
    pub token: String,
}

#[derive(Clone)]
struct RouteState {
    websocket: Arc<WebSocketState>,
    auth: Arc<TestSqlAuth>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Mode {
    Query,
    Execute,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlRequest {
    mode: Mode,
    sql: String,
    #[serde(default)]
    params: Vec<WireValue>,
}

/// A typed SQL value on the wire.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum WireValue {
    Null(()),
    Int(i64),
    Real(f64),
    Text(String),
    /// Base64 (standard alphabet) bytes.
    Blob(String),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SqlResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<Vec<WireValue>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows_affected: Option<u64>,
}

pub fn router(websocket: Arc<WebSocketState>, auth: TestSqlAuth) -> Router {
    Router::new()
        .route("/api/test/sql", post(handler))
        .with_state(RouteState {
            websocket,
            auth: Arc::new(auth),
        })
}

fn bad_request(message: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.to_string())
}

fn to_value(wire: WireValue) -> Result<Value, (StatusCode, String)> {
    Ok(match wire {
        WireValue::Null(()) => Value::NullText,
        WireValue::Int(v) => Value::Integer(v),
        WireValue::Real(v) => Value::Real(v),
        WireValue::Text(v) => Value::Text(v),
        WireValue::Blob(v) => Value::Blob(
            BASE64_STANDARD
                .decode(v)
                .map_err(|e| bad_request(format!("invalid base64 blob: {e}")))?,
        ),
    })
}

fn to_wire(value: Value) -> WireValue {
    match value {
        Value::NullInteger | Value::NullReal | Value::NullText | Value::NullBlob => {
            WireValue::Null(())
        }
        Value::Integer(v) => WireValue::Int(v),
        Value::Real(v) => WireValue::Real(v),
        Value::Text(v) => WireValue::Text(v),
        Value::Blob(v) => WireValue::Blob(BASE64_STANDARD.encode(v)),
    }
}

/// The default tenant's database (the deployment's pool when it has no
/// runtime of its own).
fn default_database(state: &WebSocketState) -> Database {
    let tenant = state.default_tenant();
    state
        .runtime_for(&tenant)
        .map_or_else(
            || Arc::clone(&state.deps.app_state.db_pool),
            |runtime| Arc::clone(&runtime.db),
        )
        .global()
        .clone()
}

async fn handler(
    State(state): State<RouteState>,
    headers: HeaderMap,
    Json(req): Json<SqlRequest>,
) -> Result<Json<SqlResponse>, (StatusCode, String)> {
    let provided = headers
        .get(AUTH_HEADER)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if provided.is_empty() || provided != state.auth.token {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing or invalid X-Waddle-Test-Token".to_string(),
        ));
    }

    let params = req
        .params
        .into_iter()
        .map(to_value)
        .collect::<Result<Vec<_>, _>>()?;
    let db = default_database(&state.websocket);
    let mut tx = db
        .begin()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("begin: {e}")))?;
    let response = match req.mode {
        Mode::Query => {
            let mut rows = tx.query(&req.sql, params).await.map_err(bad_request)?;
            let columns = rows.column_count();
            let mut out = Vec::new();
            while let Some(row) = rows.next().await.map_err(bad_request)? {
                let mut values = Vec::with_capacity(columns);
                for idx in 0..columns {
                    values.push(to_wire(row.value(idx).map_err(bad_request)?));
                }
                out.push(values);
            }
            SqlResponse {
                rows: Some(out),
                rows_affected: None,
            }
        }
        Mode::Execute => SqlResponse {
            rows: None,
            rows_affected: Some(tx.execute(&req.sql, params).await.map_err(bad_request)?),
        },
    };
    tx.commit()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("commit: {e}")))?;
    Ok(Json(response))
}
